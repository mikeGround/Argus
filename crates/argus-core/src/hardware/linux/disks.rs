//! Physical disks: identity from sysfs, activity from `/proc/diskstats`,
//! temperature from the drive's hwmon sensor.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{millidegrees, read, read_u64};
use crate::hardware::{DiskInfo, DiskStats};

const RESCAN: Duration = Duration::from_secs(10);
/// Asking a drive its temperature is a command to it, which wakes it from its
/// power saving: only while it is in use, and not at every sample.
const TEMPERATURE_EVERY: Duration = Duration::from_secs(5);
/// How long the last temperature of a drive nobody uses is shown.
const TEMPERATURE_HELD: Duration = Duration::from_secs(120);

/// The names of all disks seen, by the number the model gives each. A disk
/// keeps its number while Argus runs, whatever else is plugged in.
static NUMBERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn number_of(name: &str) -> u32 {
    let mut names = NUMBERS.lock().unwrap_or_else(|error| error.into_inner());
    let index = names
        .iter()
        .position(|known| known == name)
        .unwrap_or_else(|| {
            names.push(name.to_owned());
            names.len() - 1
        });
    index as u32
}

/// The kernel's name (`nvme0n1`) of the disk with this number.
pub(super) fn name_of(index: u32) -> Option<String> {
    NUMBERS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(index as usize)
        .cloned()
}

fn is_whole_disk(name: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let lettered = |prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase()))
    };
    lettered("sd")
        || lettered("vd")
        || lettered("xvd")
        || name.strip_prefix("mmcblk").is_some_and(digits)
        || name
            .strip_prefix("nvme")
            .and_then(|rest| rest.split_once('n'))
            .is_some_and(|(controller, namespace)| digits(controller) && digits(namespace))
}

/// The disks a block device lives on: itself, the disk of a partition, or
/// those below an encrypted, logical or striped volume.
fn disks_below(name: &str, depth: u32, out: &mut Vec<String>) {
    if is_whole_disk(name) {
        if !out.iter().any(|known| known == name) {
            out.push(name.to_owned());
        }
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(real) = std::fs::canonicalize(format!("/sys/class/block/{name}")) else {
        return;
    };
    if real.join("partition").exists() {
        let disk = real.parent().and_then(Path::file_name);
        if let Some(disk) = disk.and_then(|disk| disk.to_str()) {
            disks_below(disk, depth - 1, out);
        }
        return;
    }
    for below in std::fs::read_dir(real.join("slaves"))
        .into_iter()
        .flatten()
        .flatten()
    {
        disks_below(&below.file_name().to_string_lossy(), depth - 1, out);
    }
}

/// `mountinfo` writes spaces and the like as `\040`.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'\\')
            .then(|| text.get(at + 1..at + 4))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        out.push(code.unwrap_or(bytes[at]));
        at += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Each mounted device (`/dev/…`) and the shortest path it is mounted at:
/// bind mounts and subvolumes repeat the same one.
fn mounts(mountinfo: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in mountinfo.lines() {
        let Some((mount, source)) = line.split_once(" - ") else {
            continue;
        };
        let Some(path) = mount.split(' ').nth(4).map(unescape) else {
            continue;
        };
        let Some(device) = source
            .split(' ')
            .nth(1)
            .filter(|source| source.starts_with("/dev/"))
            .map(unescape)
        else {
            continue;
        };
        match out.iter_mut().find(|(known, _)| *known == device) {
            Some((_, shortest)) if path.len() < shortest.len() => *shortest = path,
            Some(_) => {}
            None => out.push((device, path)),
        }
    }
    out
}

/// What to call a mounted volume: its path, or the name alone where the
/// desktop mounted it for an account (`/run/media/<account>/<name>`).
fn volume_name(path: String) -> String {
    let name = ["/run/media/", "/media/"]
        .iter()
        .find_map(|root| path.strip_prefix(root)?.split_once('/'))
        .map(|(_, name)| name)
        .filter(|name| !name.is_empty() && !name.contains('/'));
    name.map(str::to_owned).unwrap_or(path)
}

/// Whether the desktop named the mount after the volume's identifier, for
/// want of a label.
fn is_identifier(name: &str) -> bool {
    !name.contains('/') && Path::new("/dev/disk/by-uuid").join(name).exists()
}

/// The volumes on each disk.
pub(super) fn volumes() -> HashMap<String, Vec<String>> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (device, path) in mounts(&text) {
        // `/dev/mapper/…` links to the device proper.
        let Some(name) = std::fs::canonicalize(&device)
            .ok()
            .and_then(|real| Some(real.file_name()?.to_str()?.to_owned()))
        else {
            continue;
        };
        let path = Some(volume_name(path))
            .filter(|path| !is_identifier(path))
            .unwrap_or_else(|| name.clone());
        let mut disks = Vec::new();
        disks_below(&name, 6, &mut disks);
        for disk in disks {
            let paths = out.entry(disk).or_default();
            if !paths.contains(&path) {
                paths.push(path.clone());
            }
        }
    }
    for paths in out.values_mut() {
        paths.sort();
    }
    out
}

/// The driver of the controller the disk is attached to, such as `ahci`.
fn controller_driver(device: &Path) -> Option<String> {
    device.ancestors().find_map(|folder| {
        let subsystem = std::fs::read_link(folder.join("subsystem")).ok()?;
        let bus = subsystem.file_name()?.to_str()?;
        if !matches!(bus, "pci" | "platform" | "virtio") {
            return None;
        }
        let driver = std::fs::read_link(folder.join("driver")).ok()?;
        Some(driver.file_name()?.to_str()?.to_owned())
    })
}

fn bus(name: &str, device: &str) -> &'static str {
    if name.starts_with("nvme") {
        "nvme"
    } else if name.starts_with("mmcblk") {
        "sd"
    } else if name.starts_with("vd") || name.starts_with("xvd") {
        "virtual"
    } else if device.contains("/usb") {
        "usb"
    } else if device.contains("/ata") {
        "sata"
    } else if device.contains("/session") {
        "iscsi"
    } else if device.contains("/end_device-") {
        "sas"
    } else {
        "scsi"
    }
}

pub(super) struct Disk {
    name: String,
    pub info: Arc<DiskInfo>,
    /// The hwmon folder of the drive's own thermometer.
    pub sensor: Option<PathBuf>,
    previous: Option<Counters>,
    temperature: Option<f32>,
    pub temperature_warning: Option<f32>,
    temperature_at: Option<Instant>,
    /// Transfers finished when the temperature was read.
    transfers: u64,
}

pub(super) fn describe(name: &str, volumes: Vec<String>) -> Disk {
    let base = PathBuf::from(format!("/sys/block/{name}"));
    let device = std::fs::canonicalize(base.join("device")).unwrap_or_default();
    // virtio disks report a number (`0x1af4`) for a vendor, and no model.
    let named = |text: &String| !text.starts_with("0x");
    let model = super::disk_details::Record::of(name)
        .model()
        .or_else(|| read(&device, "model"))
        .or_else(|| read(&device, "vendor"))
        .filter(named)
        .or_else(|| read(&device, "name"))
        .unwrap_or_default();
    let identity = read(&base, "wwid")
        .or_else(|| read(&device, "wwid"))
        .or_else(|| read(&device, "cid"));
    // NVMe keeps its sensor beside the controller's files, SATA in `hwmon`.
    let sensor = [device.clone(), device.join("hwmon")]
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .flatten()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix("hwmon"))
                .is_some_and(|number| !number.is_empty())
        })
        .map(|entry| entry.path());
    let info = DiskInfo {
        index: number_of(name),
        history_id: identity.unwrap_or_else(|| name.to_owned()),
        model,
        size: read_u64(&format!("/sys/block/{name}/size")).unwrap_or(0) * 512,
        bus: bus(name, &device.to_string_lossy()),
        ssd: read_u64(&format!("/sys/block/{name}/queue/rotational")).map(|rotating| rotating == 0),
        removable: read_u64(&format!("/sys/block/{name}/removable")) == Some(1),
        volumes,
        driver: controller_driver(&device),
        ..Default::default()
    };
    Disk {
        name: name.to_owned(),
        info: Arc::new(info),
        temperature_warning: sensor
            .as_deref()
            .and_then(|sensor| millidegrees(sensor, "temp1_max"))
            // Kept in kelvin by the drive, and so never a whole number.
            .map(f32::round),
        sensor,
        previous: None,
        temperature: None,
        temperature_at: None,
        transfers: 0,
    }
}

/// Running totals of a line of `/proc/diskstats`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counters {
    /// Reads and writes finished.
    transfers: u64,
    read: u64,
    written: u64,
    /// Time all transfers took together, ms.
    waited: u64,
    /// Time with a transfer under way, ms.
    busy: u64,
}

fn counters(diskstats: &str) -> HashMap<&str, Counters> {
    diskstats
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace().skip(2);
            let name = fields.next()?;
            let mut values = [0u64; 10];
            for value in &mut values {
                *value = fields.next()?.parse().ok()?;
            }
            let [
                reads,
                _,
                read,
                reading,
                writes,
                _,
                written,
                writing,
                _,
                busy,
            ] = values;
            // Sectors are 512 bytes here, whatever the disk's are.
            let counters = Counters {
                transfers: reads + writes,
                read: read * 512,
                written: written * 512,
                waited: reading + writing,
                busy,
            };
            Some((name, counters))
        })
        .collect()
}

fn fill_rates(stats: &mut DiskStats, before: Counters, now: Counters, secs: f64) {
    // Smaller totals are those of another disk of the same name.
    if secs <= 0. || now.transfers < before.transfers || now.busy < before.busy {
        return;
    }
    let rate = |before: u64, now: u64| Some((now.checked_sub(before)? as f64 / secs) as u64);
    stats.read = rate(before.read, now.read);
    stats.write = rate(before.written, now.written);
    let busy = (now.busy - before.busy) as f64 / (secs * 1000.) * 100.;
    stats.active = Some(busy.min(100.) as f32);
    let transfers = now.transfers - before.transfers;
    if transfers > 0 {
        stats.response_ms = now
            .waited
            .checked_sub(before.waited)
            .map(|waited| waited as f32 / transfers as f32);
    }
}

impl Disk {
    fn read_temperature(&mut self, transfers: u64, now: Instant) {
        let Some(sensor) = &self.sensor else { return };
        let age = self.temperature_at.map(|at| now.duration_since(at));
        if age.is_none_or(|age| age >= TEMPERATURE_EVERY && transfers != self.transfers) {
            self.temperature = millidegrees(sensor, "temp1_input");
            self.temperature_at = Some(now);
            self.transfers = transfers;
        } else if age.is_some_and(|age| age >= TEMPERATURE_HELD) {
            self.temperature = None;
        }
    }
}

#[derive(Default)]
pub(super) struct Disks {
    disks: Vec<Disk>,
    scanned: Option<Instant>,
    sampled: Option<Instant>,
}

impl Disks {
    fn rescan(&mut self) {
        let mut names: Vec<String> = std::fs::read_dir("/sys/block")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_whole_disk(name))
            // An empty card reader is no disk.
            .filter(|name| read_u64(&format!("/sys/block/{name}/size")).unwrap_or(0) > 0)
            .collect();
        names.sort_unstable();
        let mut volumes = volumes();
        let mut known: HashMap<String, Disk> = std::mem::take(&mut self.disks)
            .into_iter()
            .map(|disk| (disk.name.clone(), disk))
            .collect();
        self.disks = names
            .iter()
            .map(|name| {
                let mut disk = describe(name, volumes.remove(name).unwrap_or_default());
                if let Some(before) = known.remove(name)
                    && before.info.same_device(&disk.info)
                {
                    disk.previous = before.previous;
                    disk.temperature = before.temperature;
                    disk.temperature_at = before.temperature_at;
                    disk.transfers = before.transfers;
                    if before.info.volumes == disk.info.volumes {
                        disk.info = before.info;
                    }
                }
                disk
            })
            .collect();
    }

    pub fn sample(&mut self) -> Vec<DiskStats> {
        let now = Instant::now();
        if self
            .scanned
            .is_none_or(|at| now.duration_since(at) >= RESCAN)
        {
            self.rescan();
            self.scanned = Some(now);
        }
        let text = std::fs::read_to_string("/proc/diskstats").unwrap_or_default();
        let counters = counters(&text);
        let secs = self
            .sampled
            .replace(now)
            .map_or(0., |last| now.duration_since(last).as_secs_f64());
        self.disks
            .iter_mut()
            .map(|disk| {
                let mut stats = DiskStats {
                    info: disk.info.clone(),
                    ..Default::default()
                };
                let current = counters.get(disk.name.as_str()).copied();
                if let (Some(before), Some(current)) = (disk.previous, current) {
                    fill_rates(&mut stats, before, current, secs);
                }
                disk.previous = current;
                if let Some(current) = current {
                    disk.read_temperature(current.transfers, now);
                }
                stats.temperature = disk.temperature;
                stats.temperature_warning = disk.temperature_warning;
                stats
            })
            .collect()
    }
}

/// The sensor folders that belong to drives, which are read here alone.
pub(super) fn is_drive_sensor(folder: &Path) -> bool {
    matches!(read(folder, "name").as_deref(), Some("nvme" | "drivetemp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_physical_disks_are_listed() {
        for name in [
            "sda", "sdab", "nvme0n1", "nvme10n3", "mmcblk0", "vda", "xvdb",
        ] {
            assert!(is_whole_disk(name), "{name}");
        }
        for name in [
            "sda1",
            "nvme0n1p1",
            "nvme0c0n1",
            "mmcblk0p2",
            "mmcblk0boot0",
            "loop0",
            "zram0",
            "dm-0",
        ] {
            assert!(!is_whole_disk(name), "{name}");
        }
    }

    #[test]
    fn a_device_is_listed_once_at_its_shortest_path() {
        let text = "30 1 0:27 /@home /home rw - btrfs /dev/nvme0n1p2 rw\n\
            31 1 0:27 /@ / rw shared:1 - btrfs /dev/nvme0n1p2 rw\n\
            32 1 8:1 / /mnt/My\\040Disk rw - ext4 /dev/sda1 rw\n\
            33 1 0:5 / /proc rw - proc proc rw\n";
        let expected = [("/dev/nvme0n1p2", "/"), ("/dev/sda1", "/mnt/My Disk")];
        assert_eq!(
            mounts(text),
            expected.map(|(device, path)| (device.to_owned(), path.to_owned()))
        );
    }

    #[test]
    fn a_volume_the_desktop_mounted_goes_by_its_name() {
        for (path, name) in [
            ("/run/media/user/My Disk", "My Disk"),
            ("/media/user/Data", "Data"),
            ("/media/cdrom", "/media/cdrom"),
            ("/", "/"),
            ("/home", "/home"),
        ] {
            assert_eq!(volume_name(path.to_owned()), name);
        }
    }

    #[test]
    fn rates_come_from_two_lines_of_counters() {
        let before = counters("259 0 nvme0n1 100 0 800 50 200 0 1600 150 0 1000 200 0 0 0 0");
        let now = counters("259 0 nvme0n1 110 0 1800 70 210 0 1600 190 2 1500 260");
        let mut stats = DiskStats::default();
        fill_rates(&mut stats, before["nvme0n1"], now["nvme0n1"], 2.);
        assert_eq!((stats.read, stats.write), (Some(256_000), Some(0)));
        assert_eq!((stats.active, stats.response_ms), (Some(25.), Some(3.)));
        // Fewer than before: another disk.
        let mut stats = DiskStats::default();
        fill_rates(&mut stats, now["nvme0n1"], before["nvme0n1"], 2.);
        assert_eq!((stats.read, stats.active), (None, None));
    }
}
