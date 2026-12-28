//! What sysfs and udev know of a disk, for its details page. Its health takes
//! rights Argus does not have; the host asks UDisks for it.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{disks, read, read_trimmed};
use crate::hardware::disk_details::{
    AtaIdentity, DiskDetails, DiskIdentity, DiskQuery, DiskQueryState, DiskQueryStatus,
    NvmeIdentity, NvmeVersion, PcieLink, PcieLinkRate, UsbDevice, UsbLink, UsbSpeed,
};

/// What udev recorded of a block device: the drive's own full names, where
/// sysfs cuts a SATA model at 16 characters.
pub(super) struct Record(String);

impl Record {
    pub fn of(name: &str) -> Self {
        let number = read_trimmed(&format!("/sys/block/{name}/dev")).unwrap_or_default();
        Self(std::fs::read_to_string(format!("/run/udev/data/b{number}")).unwrap_or_default())
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.lines().find_map(|line| {
            let value = line.strip_prefix("E:")?.strip_prefix(key)?;
            value
                .strip_prefix('=')
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    }

    fn told(&self, key: &str) -> Option<bool> {
        self.get(key).map(|value| value != "0")
    }

    /// The model, with spaces as the drive has them.
    pub fn model(&self) -> Option<String> {
        let text = self
            .get("ID_MODEL_ENC")
            .or_else(|| self.get("ID_MODEL"))?
            .replace("\\x20", " ");
        let text = text.trim();
        (!text.is_empty() && !text.contains("\\x")).then(|| text.to_owned())
    }
}

fn pcie_link(device: &Path) -> Option<PcieLink> {
    let function = device.ancestors().find(|folder| {
        std::fs::read_link(folder.join("subsystem")).is_ok_and(|bus| bus.ends_with("pci"))
    })?;
    let rate = |which: &str| {
        let generation = super::pcie_generation(&read(function, &format!("{which}_link_speed"))?)?;
        let lanes = read(function, &format!("{which}_link_width"))?;
        Some(PcieLinkRate {
            generation,
            lanes: lanes.parse().ok().filter(|lanes| *lanes > 0)?,
        })
    };
    Some(PcieLink {
        current: rate("current"),
        maximum: rate("max"),
        // The kernel marks what is reached through Thunderbolt or USB4.
        tunneled: function
            .ancestors()
            .any(|folder| read(folder, "removable").is_some_and(|place| place == "removable")),
    })
}

fn usb(device: &Path) -> Option<(UsbDevice, Option<UsbLink>)> {
    let device = device
        .ancestors()
        .find(|folder| folder.join("idVendor").exists())?;
    let hex = |name: &str| u16::from_str_radix(&read(device, name)?, 16).ok();
    let mbps: f32 = read(device, "speed")?.parse().ok()?;
    let speed = match mbps {
        ..2.0 => UsbSpeed::Low,
        ..13. => UsbSpeed::Full,
        ..481. => UsbSpeed::High,
        _ => UsbSpeed::Super,
    };
    let lanes: Option<u8> = read(device, "rx_lanes").and_then(|lanes| lanes.parse().ok());
    let plus = mbps > 5000.;
    Some((
        UsbDevice {
            vendor_id: hex("idVendor")?,
            product_id: hex("idProduct")?,
            revision: hex("bcdDevice"),
        },
        Some(UsbLink {
            speed,
            super_speed_capable: None,
            super_speed_plus: (speed == UsbSpeed::Super).then_some(plus),
            super_speed_plus_capable: None,
            lane_mbps: plus.then(|| (mbps as u32) / u32::from(lanes.unwrap_or(1).max(1))),
            lanes: lanes.filter(|_| plus),
        }),
    ))
}

/// Gbit/s, from "6.0 Gbps".
fn gbps(text: &str) -> Option<f32> {
    text.strip_suffix("Gbps")?.trim().parse().ok()
}

fn ata_identity(record: &Record, device: &Path) -> Option<AtaIdentity> {
    record.get("ID_ATA")?;
    let port = device.components().find_map(|part| {
        let number = part.as_os_str().to_str()?.strip_prefix("ata")?;
        number.parse::<u32>().ok()
    });
    let current = port.and_then(|port| {
        gbps(&read_trimmed(&format!(
            "/sys/class/ata_link/link{port}/sata_spd"
        ))?)
    });
    // udev knows no third generation; the link itself shows it.
    let maximum = [
        ("ID_ATA_SATA_SIGNAL_RATE_GEN2", 3.),
        ("ID_ATA_SATA_SIGNAL_RATE_GEN1", 1.5),
    ]
    .into_iter()
    .find(|(key, _)| record.told(key) == Some(true))
    .map(|(_, gbps)| gbps)
    .filter(|maximum| current.is_none_or(|current| current <= *maximum));
    let rotation = record
        .get("ID_ATA_ROTATION_RATE_RPM")
        .and_then(|rpm| rpm.parse::<u16>().ok());
    Some(AtaIdentity {
        model: record.model(),
        serial_number: record.get("ID_SERIAL_SHORT").map(str::to_owned),
        firmware_revision: record.get("ID_REVISION").map(str::to_owned),
        smart_supported: record.told("ID_ATA_FEATURE_SET_SMART"),
        smart_enabled: record.told("ID_ATA_FEATURE_SET_SMART_ENABLED"),
        rotation_rpm: rotation.filter(|rpm| *rpm > 0),
        solid_state: rotation.map(|rpm| rpm == 0),
        major_version: None,
        sata_current_gbps: current,
        sata_maximum_gbps: maximum,
        write_cache_supported: record.told("ID_ATA_WRITE_CACHE"),
        ncq_supported: read(device, "queue_depth")
            .and_then(|depth| depth.parse::<u32>().ok())
            .map(|depth| depth > 1),
        udma_current_mode: None,
        udma_maximum_mode: None,
    })
}

/// The kernel's name of the disk with this number.
pub fn disk_name(index: u32) -> Option<String> {
    disks::name_of(index).filter(|name| Path::new("/sys/block").join(name).exists())
}

/// Reads a disk's details, without its health. `queries` says when the disk
/// is not there any more.
pub fn query(index: u32) -> DiskDetails {
    let mut details = DiskDetails {
        index,
        queried_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        ..Default::default()
    };
    let Some(name) = disk_name(index) else {
        details.queries.push(DiskQueryStatus {
            query: DiskQuery::Open,
            state: DiskQueryState::Unavailable,
            win32_error: None,
        });
        return details;
    };
    let base = Path::new("/sys/block").join(&name);
    let disk = disks::describe(&name, disks::volumes().remove(&name).unwrap_or_default());
    let info = disk.info;
    let device = std::fs::canonicalize(base.join("device")).unwrap_or_default();
    let record = Record::of(&name);
    let number = |name: &str| read(&base, name)?.parse::<u64>().ok();
    let model = Some(info.model.clone()).filter(|model| !model.is_empty());
    let serial = read(&device, "serial")
        .or_else(|| record.get("ID_SERIAL_SHORT").map(str::to_owned))
        .filter(|serial| !serial.is_empty());
    let firmware = read(&device, "firmware_rev")
        .or_else(|| record.get("ID_REVISION").map(str::to_owned))
        .or_else(|| read(&device, "rev"));
    let trim = number("queue/discard_max_bytes").map(|bytes| bytes > 0);
    details.identity = Some(DiskIdentity {
        model: model.clone(),
        serial_number: serial.clone(),
        firmware_revision: firmware.clone(),
        bus: info.bus.to_owned(),
        bus_code: 0,
        removable: info.removable,
    });
    details.capacity_bytes = Some(info.size);
    details.volumes = info.volumes.clone();
    details.solid_state = info.ssd;
    details.logical_sector_bytes = number("queue/logical_block_size").map(|bytes| bytes as u32);
    details.physical_sector_bytes = number("queue/physical_block_size").map(|bytes| bytes as u32);
    details.trim_enabled = trim;
    details.driver = info.driver.clone();
    if info.bus == "nvme" {
        details.pcie_link = pcie_link(&device);
        details.nvme_identity = Some(NvmeIdentity {
            model,
            serial_number: serial,
            firmware_revision: firmware,
            version: None,
            volatile_write_cache: read(&base, "queue/write_cache")
                .is_some_and(|mode| mode == "write back"),
            dataset_management: trim == Some(true),
            warning_temperature_celsius: disk.temperature_warning,
            critical_temperature_celsius: disk
                .sensor
                .and_then(|sensor| super::millidegrees(&sensor, "temp1_crit"))
                .map(f32::round),
        });
    } else {
        details.ata_identity = ata_identity(&record, &device);
    }
    if let Some((device, link)) = usb(&device) {
        details.usb_device = Some(device);
        details.usb_link = link;
    }
    details
}

/// The NVMe version of "1.3" or "1.4.0".
pub fn nvme_version(text: &str) -> Option<NvmeVersion> {
    let mut parts = text.split('.').map(str::parse::<u16>);
    Some(NvmeVersion {
        major: parts.next()?.ok()?,
        minor: parts.next()?.ok()? as u8,
        tertiary: parts.next().and_then(Result::ok).unwrap_or(0) as u8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drives_udev_record_is_read() {
        let record = Record(
            "N:sda\nE:ID_ATA=1\nE:ID_MODEL=CONTOSO_SSD\n\
             E:ID_MODEL_ENC=CONTOSO\\x20SSD\\x20\\x20\n\
             E:ID_ATA_ROTATION_RATE_RPM=0\nE:ID_ATA_SATA_SIGNAL_RATE_GEN2=1\n\
             E:ID_ATA_FEATURE_SET_SMART=1\nE:ID_ATA_FEATURE_SET_SMART_ENABLED=0\n"
                .into(),
        );
        assert_eq!(record.model().as_deref(), Some("CONTOSO SSD"));
        let ata = ata_identity(&record, Path::new("/sys/devices/ata9999/host0")).unwrap();
        assert_eq!((ata.solid_state, ata.rotation_rpm), (Some(true), None));
        assert_eq!(ata.sata_maximum_gbps, Some(3.));
        assert_eq!(
            (ata.smart_supported, ata.smart_enabled),
            (Some(true), Some(false))
        );
        assert_eq!(gbps("6.0 Gbps"), Some(6.));
        assert_eq!(gbps("<unknown>"), None);
    }

    #[test]
    fn versions_have_two_or_three_parts() {
        let version = nvme_version("1.4").unwrap();
        assert_eq!((version.major, version.minor, version.tertiary), (1, 4, 0));
        assert_eq!(nvme_version("2.0.1").unwrap().tertiary, 1);
        assert!(nvme_version("").is_none());
    }
}
