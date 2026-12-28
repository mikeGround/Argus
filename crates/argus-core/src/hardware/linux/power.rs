//! The processor's power from its energy counters. They are root's to read
//! unless the administrator opened them; otherwise the privileged helper
//! reads them.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::read;
use crate::hardware::CpuPower;

/// One domain's counter.
#[derive(Clone, Debug, PartialEq)]
pub struct EnergyZone {
    /// The folder, `intel-rapl:0:0`: a processor's domain is below its package.
    pub zone: String,
    pub name: String,
    pub millijoules: u64,
    /// The value at which the counter starts over.
    pub range: u64,
}

/// Counters read together.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EnergyReading {
    /// Time of the reading by a clock of its own; equal while it is the same
    /// reading.
    pub micros: u64,
    pub zones: Vec<EnergyZone>,
}

/// Reads the counters through the privileged helper.
pub type EnergyFn = fn() -> Option<EnergyReading>;

static ENERGY: OnceLock<EnergyFn> = OnceLock::new();

/// Installs the privileged reader. Only the first installation counts.
pub fn set_energy_fn(read: EnergyFn) {
    let _ = ENERGY.set(read);
}

/// More than any processor takes: a counter that was reset, not a reading.
const HIGHEST_WATTS: f64 = 5000.;
/// Without the counters it is asked again only so often.
const RETRY: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Meter {
    last: Option<EnergyReading>,
    power: CpuPower,
}

impl Meter {
    fn advance(&mut self, reading: EnergyReading) -> CpuPower {
        let Some(last) = &self.last else {
            self.last = Some(reading);
            return CpuPower::default();
        };
        if reading.micros == last.micros {
            return self.power.clone();
        }
        let mut power = CpuPower::default();
        // A clock that went back belongs to a helper started anew.
        if let Some(micros) = reading.micros.checked_sub(last.micros) {
            let before: HashMap<&str, u64> = last
                .zones
                .iter()
                .map(|zone| (zone.zone.as_str(), zone.millijoules))
                .collect();
            for zone in &reading.zones {
                let Some(&before) = before.get(zone.zone.as_str()) else {
                    continue;
                };
                let millijoules = match zone.millijoules.checked_sub(before) {
                    Some(used) => used,
                    None => (zone.millijoules + zone.range).saturating_sub(before),
                };
                let watts = millijoules as f64 * 1000. / micros as f64;
                if watts > HIGHEST_WATTS {
                    continue;
                }
                let domain = match zone.name.as_str() {
                    "core" => &mut power.cores,
                    "uncore" => &mut power.graphics,
                    "dram" => &mut power.memory,
                    name if name.starts_with("package") => &mut power.package,
                    _ => continue,
                };
                // Several processors add up.
                *domain = Some(domain.unwrap_or(0.) + watts as f32);
            }
        }
        self.last = Some(reading);
        self.power = power.clone();
        power
    }
}

/// The counters' folders and names; they do not come and go.
fn zones() -> Vec<(std::path::PathBuf, String, String)> {
    let mut out: Vec<_> = std::fs::read_dir("/sys/class/powercap")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let zone = entry.file_name().into_string().ok()?;
            zone.starts_with("intel-rapl:")
                .then(|| Some((entry.path(), read(&entry.path(), "name")?, zone)))?
        })
        .collect();
    out.sort();
    out
}

pub(super) struct Power {
    zones: Vec<(std::path::PathBuf, String, String)>,
    start: Instant,
    meter: Meter,
    absent: Option<Instant>,
}

impl Default for Power {
    fn default() -> Self {
        Self {
            zones: zones(),
            start: Instant::now(),
            meter: Meter::default(),
            absent: None,
        }
    }
}

impl Power {
    fn direct(&self) -> Option<EnergyReading> {
        let micros = self.start.elapsed().as_micros() as u64;
        let zones = self
            .zones
            .iter()
            .map(|(folder, name, zone)| {
                let millijoules = |file| Some(read(folder, file)?.parse::<u64>().ok()? / 1000);
                Some(EnergyZone {
                    zone: zone.clone(),
                    name: name.clone(),
                    millijoules: millijoules("energy_uj")?,
                    range: millijoules("max_energy_range_uj")?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(EnergyReading { micros, zones })
    }

    pub fn sample(&mut self) -> CpuPower {
        if self.zones.is_empty() || self.absent.is_some_and(|at| at.elapsed() < RETRY) {
            return CpuPower::default();
        }
        match self.direct().or_else(|| ENERGY.get()?()) {
            Some(reading) => {
                self.absent = None;
                self.meter.advance(reading)
            }
            None => {
                self.absent = Some(Instant::now());
                self.meter = Meter::default();
                CpuPower::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(micros: u64, package: u64, cores: u64) -> EnergyReading {
        let zone = |zone: &str, name: &str, millijoules| EnergyZone {
            zone: zone.into(),
            name: name.into(),
            millijoules,
            range: 100_000,
        };
        EnergyReading {
            micros,
            zones: vec![
                zone("intel-rapl:0", "package-0", package),
                zone("intel-rapl:0:0", "core", cores),
                zone("intel-rapl:1", "psys", 7),
            ],
        }
    }

    #[test]
    fn power_is_the_energy_used_since_the_last_reading() {
        let mut meter = Meter::default();
        assert_eq!(meter.advance(reading(0, 1000, 0)).package, None);
        let power = meter.advance(reading(2_000_000, 91_000, 30_000));
        assert_eq!(power.package, Some(45.));
        assert_eq!(power.cores, Some(15.));
        assert_eq!((power.graphics, power.memory), (None, None));
        // The same reading again says the same.
        let again = meter.advance(reading(2_000_000, 91_000, 30_000));
        assert_eq!((again.package, again.cores), (Some(45.), Some(15.)));
        // The package's counter starts over.
        let power = meter.advance(reading(3_000_000, 11_000, 40_000));
        assert_eq!(power.package, Some(20.));
    }

    #[test]
    fn a_helper_started_anew_gives_no_power_at_first() {
        let mut meter = Meter::default();
        meter.advance(reading(9_000_000, 1000, 0));
        assert_eq!(meter.advance(reading(0, 2000, 0)).package, None);
        assert_eq!(
            meter.advance(reading(1_000_000, 12_000, 0)).package,
            Some(10.)
        );
    }

    #[test]
    fn a_reset_counter_gives_no_power() {
        let mut meter = Meter::default();
        meter.advance(reading(0, 99_000, 0));
        assert_eq!(meter.advance(reading(1_000, 98_000, 0)).package, None);
    }

    #[test]
    fn two_processors_add_up() {
        let two = |micros, energy| {
            let mut reading = reading(micros, energy, 0);
            let mut second = reading.zones[0].clone();
            second.zone = "intel-rapl:9".into();
            second.name = "package-1".into();
            reading.zones.push(second);
            reading
        };
        let mut meter = Meter::default();
        meter.advance(two(0, 0));
        assert_eq!(meter.advance(two(1_000_000, 20_000)).package, Some(40.));
    }
}
