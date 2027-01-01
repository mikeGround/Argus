//! Temperatures and fan speeds from hwmon, and the processors' clocks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::cpu::socket_number;
use super::{millidegrees, processor_place, read, read_trimmed};
use crate::hardware::{
    BoardMetric, BoardMetricKind, CcdTemperature, CoreTemperature, CpuCoreSensors, CpuFanReading,
    CpuInfo, CpuMetricKind, CpuSensorSource, CpuSensors, MemorySensors, MemoryTemperature,
    SensorState,
};

/// Drivers come late, and some sensors with a device that is plugged in.
const RESCAN: Duration = Duration::from_secs(30);

/// A physical core: its first processor and its number in the model.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Core {
    processor: u32,
    number: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Role {
    /// The kernel's number of the package, where the driver tells it.
    Package(Option<u32>),
    Core(Core),
    /// AMD's control value, which can be above the real temperature.
    Control,
    Ccd(u8),
    Board(BoardMetricKind),
    /// The module's address on its bus.
    Memory(u8),
}

struct Thermometer {
    folder: PathBuf,
    input: String,
    limit: Option<f32>,
    role: Role,
}

struct Fan {
    folder: PathBuf,
    input: String,
    header: Option<String>,
}

/// A supply of the mainboard's.
struct Supply {
    folder: PathBuf,
    input: String,
    kind: BoardMetricKind,
}

#[derive(Default)]
pub(super) struct Sensors {
    thermometers: Vec<Thermometer>,
    fans: Vec<Fan>,
    supplies: Vec<Supply>,
    /// The chip on the mainboard that has the fans or the supplies.
    board: Option<String>,
    /// The kernel's numbers of the packages, in the order of their sockets.
    packages: Vec<u32>,
    scanned: Option<Instant>,
}

/// The physical cores by package and core number, and the packages: both are
/// counted as `cpu::cpu_info` counts them.
fn topology() -> (HashMap<(u32, u32), Core>, Vec<u32>) {
    let mut cores = HashMap::new();
    let mut packages = Vec::new();
    let online = read_trimmed("/sys/devices/system/cpu/online").unwrap_or_default();
    for cpu in super::cpu_list(&online) {
        let topology = PathBuf::from(format!("/sys/devices/system/cpu/cpu{cpu}/topology"));
        let number = |name: &str| read(&topology, name)?.parse::<u32>().ok();
        if let (Some(package), Some(core)) = (number("physical_package_id"), number("core_id")) {
            socket_number(&mut packages, package);
            let number = cores.len() as u32;
            cores.entry((package, core)).or_insert(Core {
                processor: cpu,
                number,
            });
        }
    }
    (cores, packages)
}

/// The temperature of each socket, in the order of `packages`. Empty with a
/// single socket, and where no thermometer tells its package.
fn socket_temperatures(packages: &[u32], measured: &[(u32, f32)]) -> Vec<Option<f32>> {
    let of = |package: &u32| {
        let found = measured.iter().find(|(known, _)| known == package);
        found.map(|&(_, celsius)| celsius)
    };
    let sockets: Vec<_> = packages.iter().map(of).collect();
    if sockets.len() < 2 || sockets.iter().all(Option::is_none) {
        return Vec::new();
    }
    sockets
}

/// What the label a driver gives a thermometer says it measures. Without a
/// known one its value means nothing, and it is left out.
fn role(
    chip: &str,
    label: Option<&str>,
    package: u32,
    address: Option<u8>,
    cores: &HashMap<(u32, u32), Core>,
) -> Option<Role> {
    match chip {
        "coretemp" => {
            let label = label?;
            match label.strip_prefix("Core ") {
                Some(core) => cores
                    .get(&(package, core.parse().ok()?))
                    .map(|&core| Role::Core(core)),
                None => {
                    let package = label.strip_prefix("Package id")?;
                    Some(Role::Package(package.trim().parse().ok()))
                }
            }
        }
        "k10temp" | "zenpower" => match label {
            Some("Tdie") => Some(Role::Package(None)),
            Some("Tctl") | None => Some(Role::Control),
            Some(label) => {
                let ccd: u8 = label.strip_prefix("Tccd")?.parse().ok()?;
                Some(Role::Ccd(ccd.checked_sub(1)?))
            }
        },
        // The module itself, on DDR4 and DDR5.
        "jc42" | "spd5118" => Some(Role::Memory(address?)),
        _ => match label?.to_ascii_lowercase().as_str() {
            "systin" | "system" | "motherboard" | "mainboard" | "mb temperature" => {
                Some(Role::Board(BoardMetricKind::MotherboardCelsius))
            }
            "vrm" | "vrm mos" | "vrm temperature" => Some(Role::Board(BoardMetricKind::VrmCelsius)),
            "chipset" | "pch" | "pch_chip_temp" | "chipset temperature" => {
                Some(Role::Board(BoardMetricKind::ChipsetCelsius))
            }
            "cpu socket" => Some(Role::Board(BoardMetricKind::CpuSocketCelsius)),
            // The header for a thermometer of one's own on ASUS boards.
            "t_sensor" | "t_sensor 1" => Some(Role::Board(BoardMetricKind::Probe1Celsius)),
            "t_sensor 2" => Some(Role::Board(BoardMetricKind::Probe2Celsius)),
            _ => None,
        },
    }
}

/// The supply a driver's label names. An input without a label is left out:
/// which supply it is, and by what divider, only the board's maker knows.
fn supply(label: &str) -> Option<BoardMetricKind> {
    use BoardMetricKind as Kind;
    Some(match label.to_ascii_lowercase().as_str() {
        "+12v" => Kind::Plus12Volts,
        "+5v" => Kind::Plus5Volts,
        "+3.3v" => Kind::Plus3v3Volts,
        "avcc" => Kind::AvccVolts,
        "3vsb" | "+3.3v standby" => Kind::Standby3v3Volts,
        "vbat" => Kind::BatteryVolts,
        "avsb" => Kind::AvsbVolts,
        "vcore" | "cpu vcore" | "cpu core" => Kind::VcoreVolts,
        "cpu soc" => Kind::SocVolts,
        "dram" => Kind::DramVolts,
        _ => return None,
    })
}

/// The name of a fan's connector as boards print it, "CPU_FAN", from a
/// driver's label such as "CPU Fan" or "cpu_fan".
fn header(label: &str) -> String {
    let words = label.split(|c: char| !c.is_ascii_alphanumeric());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    words.join("_").to_ascii_uppercase()
}

/// A hwmon voltage. An input nothing is connected to reads about zero.
fn volts(folder: &Path, name: &str) -> Option<f32> {
    let millivolts: f32 = read(folder, name)?.parse().ok()?;
    Some(millivolts / 1000.).filter(|volts| *volts > 0.1 && *volts < 20.)
}

/// The numbers `N` of the files `prefixN_input`, in order.
fn inputs(folder: &Path, prefix: &str) -> Vec<u32> {
    let mut numbers: Vec<u32> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name.to_str()?.strip_prefix(prefix)?;
            number.strip_suffix("_input")?.parse().ok()
        })
        .collect();
    numbers.sort_unstable();
    numbers
}

impl Sensors {
    fn rescan(&mut self) {
        let (cores, packages) = topology();
        *self = Self {
            packages,
            scanned: Some(Instant::now()),
            ..Default::default()
        };
        let mut folders: Vec<PathBuf> = std::fs::read_dir("/sys/class/hwmon")
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        folders.sort();
        for folder in folders {
            let Some(chip) = read(&folder, "name") else {
                continue;
            };
            let device = std::fs::canonicalize(folder.join("device")).unwrap_or_default();
            // Drives and graphics cards are asked where they are listed, with
            // regard to their power saving.
            if super::disks::is_drive_sensor(&folder) || device.join("drm").exists() {
                continue;
            }
            let device_name = device
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            // "coretemp.1", and an I²C address such as "0-0051".
            let package = device_name
                .rsplit_once('.')
                .and_then(|(_, number)| number.parse().ok())
                .unwrap_or(0);
            let address = device_name
                .rsplit_once('-')
                .and_then(|(_, address)| u8::from_str_radix(address.get(2..)?, 16).ok());
            for number in inputs(&folder, "temp") {
                let label = read(&folder, &format!("temp{number}_label"));
                if let Some(role) = role(&chip, label.as_deref(), package, address, &cores) {
                    self.thermometers.push(Thermometer {
                        limit: millidegrees(&folder, &format!("temp{number}_crit")),
                        input: format!("temp{number}_input"),
                        folder: folder.clone(),
                        role,
                    });
                }
            }
            for number in inputs(&folder, "fan") {
                self.board.get_or_insert_with(|| chip.clone());
                self.fans.push(Fan {
                    folder: folder.clone(),
                    input: format!("fan{number}_input"),
                    header: read(&folder, &format!("fan{number}_label")).map(|l| header(&l)),
                });
            }
            for number in inputs(&folder, "in") {
                let label = read(&folder, &format!("in{number}_label"));
                if let Some(kind) = label.as_deref().and_then(supply) {
                    self.board.get_or_insert_with(|| chip.clone());
                    self.supplies.push(Supply {
                        folder: folder.clone(),
                        input: format!("in{number}_input"),
                        kind,
                    });
                }
            }
        }
    }

    pub fn sample(&mut self) -> (Option<CpuSensors>, Option<MemorySensors>) {
        if self.scanned.is_none_or(|at| at.elapsed() >= RESCAN) {
            self.rescan();
        }
        let mut cpu = CpuSensors {
            state: SensorState::Ready,
            board_sensor: self.board.clone(),
            ..Default::default()
        };
        let mut memory = MemorySensors {
            timing_state: SensorState::Unsupported,
            temperature_state: SensorState::Ready,
            ..Default::default()
        };
        let mut found = false;
        let mut sockets = Vec::new();
        for thermometer in &self.thermometers {
            let Some(celsius) = millidegrees(&thermometer.folder, &thermometer.input) else {
                continue;
            };
            if let Role::Memory(address) = thermometer.role {
                memory
                    .temperatures
                    .push(MemoryTemperature { address, celsius });
                continue;
            }
            found = true;
            // The hottest of several processors.
            let hottest = |known: Option<f32>| Some(known.map_or(celsius, |c| c.max(celsius)));
            match thermometer.role {
                Role::Package(package) => {
                    sockets.extend(package.map(|package| (package, celsius)));
                    cpu.package_celsius = hottest(cpu.package_celsius);
                    cpu.metric(
                        CpuMetricKind::ThermalLimitCelsius,
                        thermometer.limit,
                        CpuSensorSource::Msr,
                    );
                }
                Role::Control => cpu.control_celsius = hottest(cpu.control_celsius),
                Role::Core(core) => {
                    let (group, processor) = processor_place(core.processor);
                    cpu.core_temperatures.push(CoreTemperature {
                        group,
                        processor,
                        celsius,
                    });
                    cpu.cores.push(CpuCoreSensors {
                        core: core.number,
                        group,
                        processor,
                        celsius: Some(celsius),
                        distance_to_limit: thermometer.limit.map(|limit| limit - celsius),
                        ..Default::default()
                    });
                }
                Role::Ccd(index) => cpu.ccd_temperatures.push(CcdTemperature { index, celsius }),
                Role::Board(kind) => cpu.add_board_reading(BoardMetric {
                    kind,
                    value: celsius,
                }),
                Role::Memory(_) => {}
            }
        }
        // The drivers' folders come in no order of the cores.
        cpu.cores.sort_unstable_by_key(|core| core.core);
        cpu.socket_celsius = socket_temperatures(&self.packages, &sockets);
        for (channel, fan) in self.fans.iter().enumerate() {
            let Some(rpm) = read(&fan.folder, &fan.input).and_then(|rpm| rpm.parse::<f32>().ok())
            else {
                continue;
            };
            found = true;
            cpu.board_fans.push(CpuFanReading {
                channel: channel as u8,
                rpm,
                header: fan.header.clone(),
            });
        }
        for supply in &self.supplies {
            let Some(value) = volts(&supply.folder, &supply.input) else {
                continue;
            };
            found = true;
            cpu.add_board_reading(BoardMetric {
                kind: supply.kind,
                value,
            });
        }
        let memory = (!memory.temperatures.is_empty()).then_some(memory);
        (found.then_some(cpu), memory)
    }
}

/// Each processor's clock in the order of the model, MHz, 0 where unknown,
/// and the mean of them all.
pub(super) fn clocks(cpu: &CpuInfo) -> (Option<u32>, Vec<u32>) {
    let clocks: Vec<u32> = cpu
        .threads
        .iter()
        .map(|thread| {
            let number = u32::from(thread.group) * 64 + u32::from(thread.processor);
            read_trimmed(&format!(
                "/sys/devices/system/cpu/cpu{number}/cpufreq/scaling_cur_freq"
            ))
            .and_then(|khz| khz.parse::<u32>().ok())
            .map_or(0, |khz| khz / 1000)
        })
        .collect();
    let known: Vec<u64> = clocks
        .iter()
        .filter(|mhz| **mhz > 0)
        .map(|mhz| u64::from(*mhz))
        .collect();
    let mean = (!known.is_empty()).then(|| (known.iter().sum::<u64>() / known.len() as u64) as u32);
    // Without any clock an empty list says so, not a row of zeros.
    (mean, if mean.is_some() { clocks } else { Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockets_keep_their_order_and_a_missed_reading_its_place() {
        assert!(socket_temperatures(&[0], &[(0, 40.)]).is_empty());
        assert!(socket_temperatures(&[0, 1], &[]).is_empty());
        assert_eq!(
            socket_temperatures(&[2, 0], &[(0, 50.), (2, 40.)]),
            [Some(40.), Some(50.)]
        );
        assert_eq!(socket_temperatures(&[0, 1], &[(1, 50.)]), [None, Some(50.)]);
    }

    #[test]
    fn only_a_labelled_supply_is_read() {
        assert_eq!(supply("+12V"), Some(BoardMetricKind::Plus12Volts));
        assert_eq!(supply("CPU Vcore"), Some(BoardMetricKind::VcoreVolts));
        assert_eq!(supply("3VSB"), Some(BoardMetricKind::Standby3v3Volts));
        assert_eq!(supply("VIN3"), None);
    }

    #[test]
    fn a_fans_label_becomes_its_connector() {
        for (label, shown) in [
            ("cpu_fan", Some("CPU_FAN")),
            ("System Fan #1", Some("SYSTEM_FAN_1")),
            ("Chipset", None),
        ] {
            let fan = CpuFanReading {
                header: Some(header(label)),
                ..Default::default()
            };
            assert_eq!(fan.header_name(), shown);
        }
    }

    #[test]
    fn a_label_tells_what_is_measured() {
        let core = |processor, number| Core { processor, number };
        let cores = HashMap::from([((0, 8), core(4, 2)), ((1, 8), core(20, 10))]);
        let of = |chip, label, package| role(chip, label, package, Some(0x51), &cores);
        assert_eq!(
            of("coretemp", Some("Package id 1"), 0),
            Some(Role::Package(Some(1)))
        );
        assert_eq!(of("k10temp", Some("Tdie"), 0), Some(Role::Package(None)));
        assert_eq!(
            of("coretemp", Some("Core 8"), 1),
            Some(Role::Core(core(20, 10)))
        );
        assert_eq!(of("coretemp", Some("Core 9"), 0), None);
        assert_eq!(of("k10temp", Some("Tctl"), 0), Some(Role::Control));
        assert_eq!(of("k10temp", Some("Tccd2"), 0), Some(Role::Ccd(1)));
        assert_eq!(of("spd5118", None, 0), Some(Role::Memory(0x51)));
        assert_eq!(
            of("nct6798", Some("SYSTIN"), 0),
            Some(Role::Board(BoardMetricKind::MotherboardCelsius))
        );
        assert_eq!(of("nct6798", Some("AUXTIN1"), 0), None);
        assert_eq!(
            of("nct6687", Some("CPU Socket"), 0),
            Some(Role::Board(BoardMetricKind::CpuSocketCelsius))
        );
        assert_eq!(
            of("asusec", Some("T_Sensor"), 0),
            Some(Role::Board(BoardMetricKind::Probe1Celsius))
        );
        assert_eq!(of("acpitz", None, 0), None);
    }
}
