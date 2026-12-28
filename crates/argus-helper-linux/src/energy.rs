//! The processor's energy counters (`/sys/class/powercap/intel-rapl:*`, which
//! AMD processors have too).
//!
//! Only root may read them because frequent readings tell something of what
//! other programs compute (CVE-2020-8694). The daemon therefore reads them at
//! most every half a second, whoever asks, and rounds to a millijoule.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const EVERY: Duration = Duration::from_millis(500);
const ROOT: &str = "/sys/class/powercap";

fn zones(root: &Path) -> Vec<Value> {
    let mut folders: Vec<_> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("intel-rapl:"))
        })
        .map(|entry| entry.path())
        .collect();
    folders.sort();
    folders
        .iter()
        .filter_map(|folder| {
            let text = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
            let millijoules = |name: &str| Some(text(name)?.trim().parse::<u64>().ok()? / 1000);
            Some(json!({
                "zone": folder.file_name()?.to_str()?,
                "name": text("name")?.trim(),
                "millijoules": millijoules("energy_uj")?,
                "range": millijoules("max_energy_range_uj")?,
            }))
        })
        .collect()
}

/// The counters and the time they were read, in microseconds of a clock that
/// only the daemon knows the start of.
pub fn read() -> Value {
    static LAST: Mutex<Option<(Instant, Value)>> = Mutex::new(None);
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, reply)) = last.as_ref()
        && at.elapsed() < EVERY
    {
        return reply.clone();
    }
    let at = Instant::now();
    let reply = json!({
        "ok": true,
        "micros": (at - start).as_micros() as u64,
        "zones": zones(Path::new(ROOT)),
    });
    *last = Some((at, reply.clone()));
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_zones_of_the_processor_are_told() {
        let root = std::env::temp_dir().join(format!("argus-energy-{}", std::process::id()));
        let zone = |name: &str, files: &[(&str, &str)]| {
            let folder = root.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            for (file, text) in files {
                std::fs::write(folder.join(file), text).unwrap();
            }
        };
        let package = [
            ("name", "package-0\n"),
            ("energy_uj", "1234567\n"),
            ("max_energy_range_uj", "262143328850\n"),
        ];
        zone("intel-rapl:0", &package);
        zone("intel-rapl-mmio:0", &package);
        zone("intel-rapl:0:0", &[("name", "core\n")]);
        let zones = zones(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0]["millijoules"], 1234);
        assert_eq!(zones[0]["name"], "package-0");
    }

    #[test]
    fn readings_come_no_faster_than_the_limit() {
        assert_eq!(read(), read());
    }
}
