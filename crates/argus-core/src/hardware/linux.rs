//! The hardware sections on Linux, over `/proc` and `/sys`. Only what these
//! report is filled in; every other field keeps its unknown default.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{CpuInfo, Hardware, MemoryInfo};

mod battery;
mod cpu;
pub(super) mod disk_details;
mod disks;
pub(crate) mod gpu;
mod nics;
mod npu;
mod power;
mod sensors;
pub use cpu::cpu_info;
pub(crate) use cpu::{cpu_list, processor_place};
pub use gpu::{HelperGraphics, set_helper_graphics};
pub use power::{EnergyFn, EnergyReading, EnergyZone, set_energy_fn};

/// The modules arrive once the privileged helper is installed.
const MEMORY_RETRY: Duration = Duration::from_secs(60);

fn read_trimmed(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn read_u64(path: &str) -> Option<u64> {
    read_trimmed(path).and_then(|text| text.parse().ok())
}

fn read(folder: &Path, name: &str) -> Option<String> {
    read_trimmed(folder.join(name).to_str()?)
}

/// The version of the driver in charge of `device`. Drivers that are part of
/// the kernel have none of their own.
fn driver_version(device: &Path) -> Option<String> {
    let driver = std::fs::read_link(device.join("driver")).ok()?;
    let module = driver.file_name()?.to_str()?.replace('-', "_");
    read_trimmed(&format!("/sys/module/{module}/version"))
}

/// The PCIe generation of a link speed as sysfs writes it, "16.0 GT/s PCIe".
fn pcie_generation(speed: &str) -> Option<u32> {
    match speed.split_whitespace().next()? {
        "2.5" => Some(1),
        "5.0" => Some(2),
        "8.0" => Some(3),
        "16.0" => Some(4),
        "32.0" => Some(5),
        "64.0" => Some(6),
        _ => None,
    }
}

/// A hwmon temperature; a broken sensor's impossible one is left out.
fn millidegrees(folder: &Path, name: &str) -> Option<f32> {
    let milli: f32 = read(folder, name)?.parse().ok()?;
    Some(milli / 1000.).filter(|celsius| *celsius > 0. && *celsius < 150.)
}

/// Reads the SMBIOS structure table (`/sys/firmware/dmi/tables/DMI`,
/// root-only) through the privileged helper. Installed by the host; none
/// while the helper is absent.
pub type DmiTableFn = fn() -> Option<Vec<u8>>;

static DMI_TABLE_FN: std::sync::OnceLock<DmiTableFn> = std::sync::OnceLock::new();

/// Installs the DMI table reader. Only the first installation counts.
pub fn set_dmi_table_fn(f: DmiTableFn) {
    let _ = DMI_TABLE_FN.set(f);
}

/// The modules from a raw SMBIOS structure table, as the Windows path
/// reads them; installed memory is the modules' total.
fn memory_from_dmi(table: &[u8]) -> Option<MemoryInfo> {
    // `parse_table` takes Windows' RawSMBIOSData: an 8-byte header whose
    // last four bytes are the table length.
    let mut raw = vec![0u8; 8];
    raw[4..8].copy_from_slice(&u32::try_from(table.len()).ok()?.to_le_bytes());
    raw.extend_from_slice(table);
    let mut info = MemoryInfo::default();
    super::memory::parse_table(&raw, &mut info);
    let total: u64 = info.slots.iter().filter_map(|slot| slot.capacity).sum();
    (total > 0).then_some(MemoryInfo {
        installed: total,
        ..info
    })
}

/// Installed RAM: the memory modules from the firmware tables when the
/// privileged helper reads them, else `MemTotal` (memory the kernel
/// manages, a little less than installed) with slot count, speed, form
/// factor and DRAM kind unknown.
pub(crate) fn memory_info() -> MemoryInfo {
    if let Some(info) = DMI_TABLE_FN
        .get()
        .and_then(|read| read())
        .and_then(|table| memory_from_dmi(&table))
    {
        return info;
    }
    let installed = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix("MemTotal:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|kb| kb.parse::<u64>().ok())
                    .map(|kb| kb * 1024)
            })
        })
        .unwrap_or(0);
    MemoryInfo {
        installed,
        ..Default::default()
    }
}

/// The name the system's hardware database gives the device that the sysfs
/// link `device` points to, as a person names it: the vendor's short name
/// and the model ("NVIDIA GeForce RTX 3080 12GB", "Intel Ethernet
/// Controller I225-V"). Read from udev's record of the device, else from
/// `pci.ids` for a PCI device; none where neither knows it. Remembered per
/// device: the samples ask again every time.
fn device_display_name(device: &str) -> Option<String> {
    static NAMES: std::sync::Mutex<Option<HashMap<String, Option<String>>>> =
        std::sync::Mutex::new(None);
    let real = std::fs::canonicalize(device).ok()?;
    let key = real.to_string_lossy().into_owned();
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let names = names.get_or_insert_with(HashMap::new);
    if let Some(name) = names.get(&key) {
        return name.clone();
    }
    let name = database_names(&real).map(|(vendor, model)| display_name(&vendor, &model));
    names.insert(key, name.clone());
    name
}

/// Vendor and model as the hardware database spells them.
fn database_names(real: &std::path::Path) -> Option<(String, String)> {
    let subsystem = std::fs::read_link(real.join("subsystem")).ok()?;
    let subsystem = subsystem.file_name()?.to_string_lossy().into_owned();
    let sysname = real.file_name()?.to_string_lossy().into_owned();
    if let Ok(record) = std::fs::read_to_string(format!("/run/udev/data/+{subsystem}:{sysname}")) {
        let field = |key: &str| {
            record.lines().find_map(|line| {
                line.strip_prefix("E:")?
                    .strip_prefix(key)?
                    .strip_prefix('=')
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            })
        };
        if let (Some(vendor), Some(model)) = (
            field("ID_VENDOR_FROM_DATABASE"),
            field("ID_MODEL_FROM_DATABASE"),
        ) {
            return Some((vendor, model));
        }
    }
    if subsystem != "pci" {
        return None;
    }
    let read =
        |name: &str| read_trimmed(&real.join(name).to_string_lossy()).and_then(|t| parse_hex(&t));
    pci_ids_names(read("vendor")?, read("device")?)
}

/// Vendor and device names from the `pci.ids` file the system ships.
fn pci_ids_names(vendor: u32, device: u32) -> Option<(String, String)> {
    let text = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
        .iter()
        .find_map(|path| std::fs::read(path).ok())?;
    let text = String::from_utf8_lossy(&text);
    let vendor_key = format!("{vendor:04x}  ");
    let device_key = format!("\t{device:04x}  ");
    let mut vendor_name = None;
    for line in text.lines() {
        if let Some(name) = vendor_name.as_ref() {
            if !line.starts_with('\t') && !line.starts_with('#') && !line.is_empty() {
                return None;
            }
            if let Some(model) = line.strip_prefix(device_key.as_str()) {
                return Some((String::clone(name), model.trim().to_owned()));
            }
        } else if let Some(name) = line.strip_prefix(vendor_key.as_str()) {
            vendor_name = Some(name.trim().to_owned());
        }
    }
    None
}

/// "NVIDIA Corporation" + "GA102 [GeForce RTX 3080 12GB]" -> "NVIDIA
/// GeForce RTX 3080 12GB": the vendor's short name (its bracketed name, or
/// its first word) and the model's marketing name (in brackets, or in the
/// closing parentheses, or the whole model).
fn display_name(vendor: &str, model: &str) -> String {
    let bracketed = |text: &str| {
        let start = text.find('[')?;
        let end = text[start..].find(']')? + start;
        Some(text[start + 1..end].trim().to_owned()).filter(|inner| !inner.is_empty())
    };
    let short_vendor = bracketed(vendor)
        .and_then(|inner| inner.split('/').next().map(str::to_owned))
        .or_else(|| vendor.split_whitespace().next().map(str::to_owned))
        .unwrap_or_default()
        .trim_end_matches(',')
        .to_owned();
    let model = bracketed(model)
        .or_else(|| {
            let trimmed = model.trim_end();
            let inner = trimmed.strip_suffix(')')?;
            let start = inner.rfind('(')?;
            Some(inner[start + 1..].trim().to_owned()).filter(|inner| !inner.is_empty())
        })
        .unwrap_or_else(|| model.trim().to_owned());
    if short_vendor.is_empty()
        || model
            .to_ascii_lowercase()
            .starts_with(&short_vendor.to_ascii_lowercase())
    {
        model
    } else {
        format!("{short_vendor} {model}")
    }
}

fn parse_hex(text: &str) -> Option<u32> {
    u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
}

pub(crate) struct LinuxHardwareTracker {
    cpu: Arc<CpuInfo>,
    memory: Arc<MemoryInfo>,
    memory_at: Instant,
    disks: disks::Disks,
    nics: nics::Nics,
    npus: npu::Npus,
    batteries: battery::Batteries,
    sensors: sensors::Sensors,
    power: power::Power,
}

impl LinuxHardwareTracker {
    pub fn new() -> Self {
        Self {
            cpu: Arc::new(cpu_info()),
            memory: Arc::new(memory_info()),
            memory_at: Instant::now(),
            disks: Default::default(),
            nics: nics::Nics::new(),
            npus: npu::Npus::new(),
            batteries: Default::default(),
            sensors: Default::default(),
            power: Default::default(),
        }
    }

    pub fn sample(&mut self) -> Hardware {
        if self.memory.slots.is_empty() && self.memory_at.elapsed() >= MEMORY_RETRY {
            self.memory = Arc::new(memory_info());
            self.memory_at = Instant::now();
        }
        let (cpu_mhz, core_mhz) = sensors::clocks(&self.cpu);
        let (cpu_sensors, memory_sensors) = self.sensors.sample();
        let mut hardware = Hardware {
            cpu: self.cpu.clone(),
            cpu_mhz,
            core_mhz,
            cpu_sensors,
            memory: self.memory.clone(),
            memory_sensors: memory_sensors.map(Arc::new),
            disks: self.disks.sample(),
            nics: self.nics.sample(),
            gpus: gpu::GpuReader::shared().last().gpus.clone(),
            npus: self.npus.sample(),
            batteries: self.batteries.sample(),
            power: self.power.sample(),
            ..Default::default()
        };
        // The processor's own graphics are one of its domains.
        if let Some(watts) = hardware.power.graphics {
            for gpu in hardware
                .gpus
                .iter_mut()
                .filter(|gpu| gpu.info.intel_integrated)
            {
                if gpu.board_power.is_none() {
                    gpu.board_power = Some(watts);
                    gpu.power_source = Some(super::GpuPowerSource::Rapl);
                }
            }
        }
        hardware
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn memory_modules_are_read_from_the_raw_dmi_table() {
        // Two type-17 devices of 16 GiB (one empty slot) and the end
        // marker, as /sys/firmware/dmi/tables/DMI holds them: no header.
        let device = |size: u16, locator: &[u8]| {
            let mut d = vec![0u8; 0x28];
            d[0] = 17;
            d[1] = 0x28;
            d[0x0c..0x0e].copy_from_slice(&size.to_le_bytes());
            d[0x10] = 1;
            d[0x12] = 0x22;
            d[0x15..0x17].copy_from_slice(&4800u16.to_le_bytes());
            d[0x20..0x22].copy_from_slice(&4800u16.to_le_bytes());
            d.extend_from_slice(locator);
            d.extend_from_slice(b"\0\0");
            d
        };
        let mut table = device(16384, b"DIMM A");
        table.extend(device(0, b"DIMM B"));
        table.extend(device(16384, b"DIMM C"));
        table.extend([127, 4, 0, 0, 0, 0]);
        let info = super::memory_from_dmi(&table).unwrap();
        assert_eq!(info.installed, 32 << 30);
        assert_eq!((info.slots_used, info.slots_total), (2, 3));
        assert_eq!(info.speed, Some(4800));
        assert_eq!(info.kind.as_deref(), Some("DDR5"));
        assert!(super::memory_from_dmi(&[127, 4, 0, 0, 0, 0]).is_none());
    }

    #[test]
    fn hardware_database_names_read_as_people_name_the_device() {
        use super::display_name;
        assert_eq!(
            display_name("NVIDIA Corporation", "GA102 [GeForce RTX 3080 12GB]"),
            "NVIDIA GeForce RTX 3080 12GB"
        );
        assert_eq!(
            display_name("Intel Corporation", "Ethernet Controller I225-V"),
            "Intel Ethernet Controller I225-V"
        );
        assert_eq!(
            display_name(
                "Intel Corporation",
                "600 Series Chipset Family CNVi Wi-Fi (Wi-Fi 6 AX201 160MHz)"
            ),
            "Intel Wi-Fi 6 AX201 160MHz"
        );
        assert_eq!(
            display_name(
                "Advanced Micro Devices, Inc. [AMD/ATI]",
                "Navi 21 [Radeon RX 6800/6800 XT / 6900 XT]"
            ),
            "AMD Radeon RX 6800/6800 XT / 6900 XT"
        );
        assert_eq!(
            display_name(
                "Realtek Semiconductor Co., Ltd.",
                "RTL8125 2.5GbE Controller"
            ),
            "Realtek RTL8125 2.5GbE Controller"
        );
    }
}
