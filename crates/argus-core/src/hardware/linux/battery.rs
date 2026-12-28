//! Batteries of the computer itself, from `/sys/class/power_supply`.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::read;
use crate::hardware::{BatteryInfo, BatteryStats};

/// The firmware answers slowly on many laptops, and renews its readings only
/// every few seconds.
const REFRESH: Duration = Duration::from_secs(3);

fn supplies() -> Vec<std::path::PathBuf> {
    let mut supplies: Vec<_> = std::fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    supplies.sort();
    supplies
}

fn reading(folder: &Path, mains: bool) -> Option<BatteryStats> {
    // Mice, headsets and phones have a battery too: scope "Device".
    if read(folder, "type")? != "Battery"
        || read(folder, "scope").is_some_and(|scope| scope == "Device")
        || read(folder, "present").is_some_and(|present| present == "0")
    {
        return None;
    }
    let number = |name: &str| read(folder, name)?.parse::<i64>().ok();
    let volts = number("voltage_now").map(|microvolts| microvolts as f64 / 1e6);
    let nominal = number("voltage_min_design")
        .map(|microvolts| microvolts as f64 / 1e6)
        .filter(|volts| *volts > 0.)
        .or(volts);
    // Some firmware counts energy, µWh, and some charge, µAh.
    let milliwatt_hours = |name: &str| {
        number(&format!("energy_{name}"))
            .map(|energy| energy as f64 / 1000.)
            .or_else(|| Some(number(&format!("charge_{name}"))? as f64 / 1000. * nominal?))
            .filter(|energy| *energy > 0.)
            .map(|energy| energy.round() as u32)
    };
    let capacity = milliwatt_hours("now");
    let full_capacity = milliwatt_hours("full");
    let percent = match (capacity, full_capacity, number("capacity")) {
        (Some(now), Some(full), _) => now as f32 / full as f32 * 100.,
        (_, _, Some(percent)) => percent as f32,
        _ => return None,
    };
    let state = match read(folder, "status").as_deref() {
        Some("Charging") => "charging",
        Some("Discharging") => "discharging",
        Some("Full") => "full",
        _ => "idle",
    };
    let milliwatts = number("power_now")
        .map(|microwatts| microwatts as f64 / 1000.)
        .or_else(|| Some(number("current_now")? as f64 / 1000. * volts?))
        // Only some drivers give the direction by the sign.
        .map(|power| power.abs().round() as i32);
    let rate = match state {
        "discharging" => milliwatts.map(|power| -power),
        "charging" => milliwatts,
        _ => milliwatts.map(|_| 0),
    };
    let remaining = (state == "discharging")
        .then(|| {
            number("time_to_empty_now")
                .filter(|secs| *secs > 0)
                .map(|secs| secs as u32)
                .or_else(|| {
                    let power = Some(f64::from(-rate?)).filter(|power| *power > 0.)?;
                    Some((f64::from(capacity?) / power * 3600.) as u32)
                })
        })
        .flatten();
    let part = |name: &str| number(name).filter(|value| *value > 0);
    let manufactured = part("manufacture_year")
        .zip(part("manufacture_month"))
        .zip(part("manufacture_day"))
        .map(|((year, month), day)| format!("{year:04}-{month:02}-{day:02}"));
    let id = folder.file_name()?.to_str()?.to_owned();
    Some(BatteryStats {
        info: Arc::new(BatteryInfo {
            name: read(folder, "model_name").unwrap_or_else(|| id.clone()),
            id,
            manufacturer: read(folder, "manufacturer").unwrap_or_default(),
            serial: read(folder, "serial_number").unwrap_or_default(),
            chemistry: read(folder, "technology")
                .filter(|kind| kind != "Unknown")
                .unwrap_or_default(),
            designed_capacity: milliwatt_hours("full_design"),
            full_capacity,
            // Zero is what firmware without a counter says.
            cycle_count: part("cycle_count").map(|cycles| cycles as u32),
            manufactured,
        }),
        percent: percent.clamp(0., 100.),
        capacity,
        rate,
        voltage: volts.map(|volts| (volts * 1000.) as u32),
        state,
        plugged_in: mains || matches!(state, "charging" | "full"),
        critical: read(folder, "capacity_level").is_some_and(|level| level == "Critical"),
        remaining,
        temperature: number("temp").map(|tenths| tenths as f32 / 10.),
    })
}

#[derive(Default)]
pub(super) struct Batteries {
    last: Vec<BatteryStats>,
    at: Option<Instant>,
}

impl Batteries {
    pub fn sample(&mut self) -> Vec<BatteryStats> {
        if self.at.is_none_or(|at| at.elapsed() >= REFRESH) {
            let supplies = supplies();
            // The adapter, or a charger on a USB-C port.
            let mains = supplies.iter().any(|supply| {
                matches!(read(supply, "type").as_deref(), Some("Mains" | "USB"))
                    && read(supply, "online").is_some_and(|online| online != "0")
            });
            self.last = supplies
                .iter()
                .filter_map(|supply| reading(supply, mains))
                .collect();
            self.at = Some(Instant::now());
        }
        self.last.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supply(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let folder = std::env::temp_dir()
            .join(format!("argus-battery-{}", std::process::id()))
            .join(name);
        std::fs::create_dir_all(&folder).unwrap();
        for (file, text) in files {
            std::fs::write(folder.join(file), text).unwrap();
        }
        folder
    }

    #[test]
    fn charge_and_current_become_energy_and_power() {
        let folder = supply(
            "BAT0",
            &[
                ("type", "Battery\n"),
                ("status", "Discharging\n"),
                ("voltage_now", "11000000\n"),
                ("voltage_min_design", "10000000\n"),
                ("charge_now", "2000000\n"),
                ("charge_full", "4000000\n"),
                ("current_now", "1000000\n"),
            ],
        );
        let battery = reading(&folder, false).unwrap();
        assert_eq!((battery.percent, battery.capacity), (50., Some(20_000)));
        assert_eq!(
            (battery.rate, battery.voltage),
            (Some(-11_000), Some(11_000))
        );
        assert_eq!(battery.remaining, Some(6545));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_mouse_is_not_the_computers_battery() {
        let files = [("type", "Battery"), ("scope", "Device"), ("capacity", "80")];
        let folder = supply("hidpp_battery_0", &files);
        assert!(reading(&folder, true).is_none());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
