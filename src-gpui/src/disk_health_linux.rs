//! A disk's health, from UDisks: the system service reads the SMART log with
//! its own rights and hands it to every account that may see the disk.

use std::collections::HashMap;
use std::time::Duration;

use argus_core::hardware::disk_details::{
    AtaAttribute, DiskCounter, DiskDetails, DiskQuery, DiskQueryState, DiskQueryStatus, NvmeHealth,
    NvmeTemperature, SmartHealth, SmartSource, disk_name, nvme_version,
};
use zbus::blocking::{Connection, Proxy, connection};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const SERVICE: &str = "org.freedesktop.UDisks2";
const NVME: &str = "org.freedesktop.UDisks2.NVMe.Controller";
const ATA: &str = "org.freedesktop.UDisks2.Drive.Ata";

type Options = HashMap<&'static str, zbus::zvariant::Value<'static>>;
/// Number, name, flags, value, worst, threshold, the value in a unit, the
/// unit, and more details.
type Attribute = (
    u8,
    String,
    u16,
    i32,
    i32,
    i32,
    i64,
    i32,
    HashMap<String, OwnedValue>,
);

fn state(error: &zbus::Error) -> DiskQueryState {
    match error {
        zbus::Error::MethodError(name, ..) => match name.as_str() {
            "org.freedesktop.UDisks2.Error.NotAuthorized"
            | "org.freedesktop.UDisks2.Error.NotAuthorizedCanObtain"
            | "org.freedesktop.DBus.Error.AccessDenied" => DiskQueryState::AccessDenied,
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner" => DiskQueryState::ServiceUnavailable,
            // A disk without that interface: no health to tell.
            "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.InvalidArgs"
            | "org.freedesktop.UDisks2.Error.NotSupported" => DiskQueryState::Unsupported,
            _ => DiskQueryState::Unavailable,
        },
        zbus::Error::InterfaceNotFound => DiskQueryState::Unsupported,
        _ => DiskQueryState::ServiceUnavailable,
    }
}

fn temperature(kelvin: u16) -> NvmeTemperature {
    NvmeTemperature {
        kelvin,
        celsius: (kelvin != 0 && kelvin != u16::MAX).then_some(f32::from(kelvin) - 273.15),
    }
}

/// The log as UDisks names its fields. It leaves out how many commands the
/// host sent, which the scope tells the page.
fn nvme_health(
    log: &HashMap<String, OwnedValue>,
    warnings: &[String],
    kelvin: u16,
    hours: u64,
) -> Option<NvmeHealth> {
    let number = |key: &str| -> Option<u64> {
        let value = log.get(key)?;
        u64::try_from(value)
            .ok()
            .or_else(|| u32::try_from(value).ok().map(u64::from))
            .or_else(|| u16::try_from(value).ok().map(u64::from))
            .or_else(|| u8::try_from(value).ok().map(u64::from))
    };
    let count = |key: &str| DiskCounter(number(key).unwrap_or(0).into());
    let share = |key: &str| {
        number(key)
            .filter(|percent| *percent <= 100)
            .map(|percent| percent as u8)
    };
    let used = u8::try_from(number("percent_used")?).ok()?;
    let sensors: Vec<u16> = log
        .get("temp_sensors")
        .and_then(|sensors| sensors.try_clone().ok())
        .and_then(|sensors| sensors.try_into().ok())
        .unwrap_or_default();
    let bytes = |key: &str| number(key).map(|bytes| DiskCounter(bytes.into()));
    // The drive counts thousands of 512-byte blocks.
    let units = |bytes: Option<DiskCounter>| DiskCounter(bytes.map_or(0, |b| b.0 / 512_000));
    let (read, written) = (bytes("total_data_read"), bytes("total_data_written"));
    let bits = [
        "spare",
        "temperature",
        "degraded",
        "readonly",
        "volatile_mem",
        "pmr_readonly",
    ];
    let critical_warning = bits
        .iter()
        .enumerate()
        .filter(|(_, name)| warnings.iter().any(|warning| warning == *name))
        .fold(0, |mask, (bit, _)| mask | 1 << bit);
    Some(NvmeHealth {
        scope: NvmeHealth::UDISKS.into(),
        critical_warning,
        temperature: temperature(kelvin),
        available_spare_percent: share("avail_spare"),
        spare_threshold_percent: share("spare_thresh"),
        percentage_used: used,
        remaining_life_percent: 100u8.saturating_sub(used),
        data_units_read: units(read),
        data_units_written: units(written),
        host_read_bytes: read,
        host_written_bytes: written,
        host_read_commands: DiskCounter(0),
        host_write_commands: DiskCounter(0),
        controller_busy_minutes: count("ctrl_busy_time"),
        power_cycles: count("power_cycles"),
        power_on_hours: DiskCounter(hours.into()),
        unsafe_shutdowns: count("unsafe_shutdowns"),
        media_errors: count("media_errors"),
        error_log_entries: count("num_err_log_entries"),
        warning_temperature_minutes: number("warning_temp_time").unwrap_or(0) as u32,
        critical_temperature_minutes: number("critical_temp_time").unwrap_or(0) as u32,
        temperature_sensors: std::array::from_fn(|index| {
            temperature(sensors.get(index).copied().unwrap_or(0))
        }),
        thermal_management: None,
    })
}

/// UDisks interprets the drive's six raw bytes; this puts the value back in
/// the unit drives count in.
fn ata_attribute(attribute: &Attribute) -> AtaAttribute {
    let &(id, _, flags, current, worst, threshold, value, unit, _) = attribute;
    let raw = match (id, unit) {
        // Milliseconds, of a count of hours.
        (9, 2) => value / 3_600_000,
        // Millikelvin.
        (_, 4) => (value - 273_150) / 1000,
        _ => value,
    };
    let byte = |value: i32| u8::try_from(value).unwrap_or(0);
    let threshold = u8::try_from(threshold).ok();
    AtaAttribute {
        id,
        flags,
        current: byte(current),
        worst: byte(worst),
        threshold,
        raw: raw.max(0).to_le_bytes()[..6].try_into().unwrap_or_default(),
        failing: threshold
            .is_some_and(|threshold| threshold > 0 && current > 0 && current <= threshold.into()),
    }
}

fn read(details: &mut DiskDetails, name: &str) -> zbus::Result<()> {
    let connection: Connection = connection::Builder::system()?
        .method_timeout(Duration::from_secs(10))
        .build()?;
    let block = Proxy::new(
        &connection,
        SERVICE,
        format!("/org/freedesktop/UDisks2/block_devices/{name}"),
        "org.freedesktop.UDisks2.Block",
    )?;
    let drive: OwnedObjectPath = block.get_property("Drive")?;
    if drive.as_str() == "/" {
        return Err(zbus::Error::InterfaceNotFound);
    }
    if name.starts_with("nvme") {
        let proxy = Proxy::new(&connection, SERVICE, drive, NVME)?;
        let log: HashMap<String, OwnedValue> =
            proxy.call("SmartGetAttributes", &(Options::new(),))?;
        let warnings: Vec<String> = proxy
            .get_property("SmartCriticalWarning")
            .unwrap_or_default();
        let kelvin = proxy.get_property("SmartTemperature").unwrap_or(0);
        let hours = proxy.get_property("SmartPowerOnHours").unwrap_or(0);
        details.nvme_health = nvme_health(&log, &warnings, kelvin, hours);
        if let Some(identity) = &mut details.nvme_identity {
            identity.version = proxy
                .get_property::<String>("NVMeRevision")
                .ok()
                .and_then(|version| nvme_version(&version));
        }
        return Ok(());
    }
    let proxy = Proxy::new(&connection, SERVICE, drive, ATA)?;
    let supported: bool = proxy.get_property("SmartSupported")?;
    if !supported {
        return Err(zbus::Error::InterfaceNotFound);
    }
    // The log as UDisks last read it: asking for a new one could wake the
    // disk, and takes an administrator.
    let attributes: Vec<Attribute> = proxy.call("SmartGetAttributes", &(Options::new(),))?;
    let kelvin: f64 = proxy.get_property("SmartTemperature").unwrap_or(0.);
    details.smart_health = Some(SmartHealth {
        source: SmartSource::Ata,
        predict_failure: proxy.get_property("SmartFailing").ok(),
        temperature_celsius: (kelvin > 0.).then_some((kelvin - 273.15) as f32),
        temperature_limit_celsius: None,
        attributes: attributes.iter().map(ata_attribute).collect(),
        counters: Vec::new(),
        scsi_asc: None,
        scsi_ascq: None,
    });
    Ok(())
}

/// A disk's details with its health.
pub fn details(index: u32) -> DiskDetails {
    let mut details = argus_core::hardware::disk_details::query(index);
    let Some(name) = disk_name(index) else {
        return details;
    };
    let state = match read(&mut details, &name) {
        Ok(()) => DiskQueryState::Ready,
        Err(error) => state(&error),
    };
    details.queries.push(DiskQueryStatus {
        query: if name.starts_with("nvme") {
            DiskQuery::NvmeHealth
        } else {
            DiskQuery::SmartAccess
        },
        state,
        win32_error: None,
    });
    details.refresh_ata_health();
    details
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_is_read_by_the_names_of_its_fields() {
        let log = HashMap::from([
            ("avail_spare".to_owned(), OwnedValue::from(98u8)),
            ("spare_thresh".to_owned(), OwnedValue::from(10u8)),
            ("percent_used".to_owned(), OwnedValue::from(3u8)),
            ("total_data_read".to_owned(), OwnedValue::from(1_024_000u64)),
            ("power_cycles".to_owned(), OwnedValue::from(12u64)),
        ]);
        let health = nvme_health(&log, &["readonly".into()], 308, 77).unwrap();
        assert_eq!(health.critical_warning, 1 << 3);
        assert_eq!(health.remaining_life_percent, 97);
        assert_eq!((health.data_units_read.0, health.power_cycles.0), (2, 12));
        assert_eq!(health.power_on_hours.0, 77);
        assert!((health.temperature.celsius.unwrap() - 34.85).abs() < 0.01);
        assert!(nvme_health(&HashMap::new(), &[], 0, 0).is_none());
    }

    #[test]
    fn a_value_goes_back_to_the_drives_unit() {
        let raw = |id, value, unit| {
            let attribute = (id, String::new(), 0, 5, 5, 10, value, unit, HashMap::new());
            let attribute = ata_attribute(&attribute);
            assert!(attribute.failing);
            attribute.raw
        };
        assert_eq!(raw(9, 7200 * 1000, 2), [2, 0, 0, 0, 0, 0]);
        assert_eq!(raw(194, 313_150, 4), [40, 0, 0, 0, 0, 0]);
        assert_eq!(raw(193, 0x1234, 1), [0x34, 0x12, 0, 0, 0, 0]);
    }
}
