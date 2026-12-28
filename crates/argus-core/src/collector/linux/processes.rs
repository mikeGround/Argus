//! The processes, from `/proc`.
//!
//! `stat` and `status` answer for every process on a default mount; `io` and
//! the `exe` link refuse other accounts' processes, which the privileged
//! helper reads when it is installed. What neither gives stays unknown.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use super::super::ProcessSource;
use super::super::linux_icons::AppIcons;
use crate::actions::{CoreReader, io_priority};
use crate::identity::{NtBirthTicks, ProcessBirthMs};
use crate::process::{Facts, ProcessCounters, ProcessExtra, ProcessRow};
use crate::procfs::{Stat, birth_ms, boot_time_secs, clock_hz, parse_stat};
use crate::sessions::LogonSession;
use crate::system::CycleUsage;

/// Regular accounts start here (`/etc/login.defs`); lower ones are the
/// system's and belong to session 0, as `nobody` does.
const FIRST_USER_UID: u32 = 1000;
const NOBODY_UID: u32 = 65534;
/// The parent of the kernel's threads.
const KTHREADD: u32 = 2;
/// A longer gap starts the rates over instead of averaging across it: the
/// machine slept, or sampling was stopped.
const MAX_INTERVAL_SECS: f64 = 35.;

/// One process's `stat` and `status`.
struct Entry {
    pid: u32,
    birth: i64,
    stat: Stat,
    /// None when the file did not answer: the process ended, or `/proc` is
    /// mounted to hide other accounts' processes.
    status: Option<Status>,
}

impl Entry {
    fn uid(&self) -> u32 {
        self.status.as_ref().map_or(0, |status| status.uid)
    }

    /// The kernel's own threads have no memory of their own.
    fn is_kernel(&self) -> bool {
        self.pid == KTHREADD || self.stat.ppid == KTHREADD
    }
}

#[derive(Default)]
struct Status {
    uid: u32,
    vm_rss: u64,
    /// Resident anonymous pages: the process's own memory, without the
    /// libraries, files and shared memory every process mapping them counts.
    /// None before Linux 4.5.
    rss_anon: Option<u64>,
    vm_hwm: u64,
    vm_size: u64,
    vm_peak: u64,
    swap: u64,
}

fn parse_status(text: &str) -> Status {
    let mut status = Status::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let number = || value.split_whitespace().next()?.parse::<u64>().ok();
        let bytes = || number().unwrap_or(0) * 1024;
        match key {
            "Uid" => status.uid = number().unwrap_or(0) as u32,
            "VmPeak" => status.vm_peak = bytes(),
            "VmSize" => status.vm_size = bytes(),
            "VmHWM" => status.vm_hwm = bytes(),
            "VmRSS" => status.vm_rss = bytes(),
            "RssAnon" => status.rss_anon = Some(bytes()),
            "VmSwap" => status.swap = bytes(),
            _ => {}
        }
    }
    status
}

/// Every process, PID 1 included, in PID order.
fn roster() -> Vec<Entry> {
    let boot = boot_time_secs();
    let mut pids: Vec<u32> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    pids.sort_unstable();
    pids.into_iter()
        .filter_map(|pid| {
            let stat = parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
            Some(Entry {
                pid,
                birth: birth_ms(boot, stat.starttime)?,
                stat,
                status: std::fs::read_to_string(format!("/proc/{pid}/status"))
                    .ok()
                    .map(|text| parse_status(&text)),
            })
        })
        .collect()
}

/// The sessions of the latest roster. The system source is asked for them
/// right after the processes were sampled, on the same thread.
static SESSIONS: Mutex<Vec<LogonSession>> = Mutex::new(Vec::new());

pub(super) fn sessions() -> Vec<LogonSession> {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn regular_account(uid: u32) -> bool {
    (FIRST_USER_UID..u32::MAX - 1).contains(&uid) && uid != NOBODY_UID
}

/// The regular accounts that have processes. An account's place gives its
/// session number, from 1: 0 is the system's.
fn accounts(entries: &[Entry]) -> Vec<u32> {
    let mut accounts: Vec<u32> = entries
        .iter()
        .map(Entry::uid)
        .filter(|&uid| regular_account(uid))
        .collect();
    accounts.sort_unstable();
    accounts.dedup();
    accounts
}

/// The account's name, asked for once: names do not change under a running
/// program.
fn account_name(uid: u32) -> Option<Arc<str>> {
    static NAMES: Mutex<Option<HashMap<u32, Option<Arc<str>>>>> = Mutex::new(None);
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    names
        .get_or_insert_default()
        .entry(uid)
        .or_insert_with(|| {
            let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
            let mut text = vec![0 as libc::c_char; 16 * 1024];
            let mut found = std::ptr::null_mut();
            // SAFETY: the entry's strings live in `text`, which outlives them.
            unsafe {
                libc::getpwuid_r(
                    uid,
                    entry.as_mut_ptr(),
                    text.as_mut_ptr(),
                    text.len(),
                    &mut found,
                );
                if found.is_null() {
                    return None;
                }
                let name = std::ffi::CStr::from_ptr((*found).pw_name).to_string_lossy();
                (!name.is_empty()).then(|| Arc::from(name.as_ref()))
            }
        })
        .clone()
}

/// `/proc/<pid>/io`: what went through read and write calls, and what of it
/// reached a disk.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Transfers {
    read: u64,
    written: u64,
    reads: u64,
    writes: u64,
    disk_read: u64,
    disk_written: u64,
}

fn parse_io(text: &str) -> Transfers {
    let mut io = Transfers::default();
    let mut cancelled = 0;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().parse().unwrap_or(0);
        match key {
            "rchar" => io.read = value,
            "wchar" => io.written = value,
            "syscr" => io.reads = value,
            "syscw" => io.writes = value,
            "read_bytes" => io.disk_read = value,
            "write_bytes" => io.disk_written = value,
            "cancelled_write_bytes" => cancelled = value,
            _ => {}
        }
    }
    // Written to the cache and deleted before it reached the disk.
    io.disk_written = io.disk_written.saturating_sub(cancelled);
    io
}

/// What the privileged helper read for a process this account may not.
#[derive(Clone, Debug, Default)]
pub struct HelperProcess {
    pub pid: u32,
    pub path: Option<String>,
    /// The process's `io` file as it is.
    pub io: Option<String>,
}

/// Reads the `exe` link and the `io` file of the given processes through the
/// privileged helper; answers nothing for those it cannot read.
pub type HelperProcessFn = fn(&[u32]) -> Vec<HelperProcess>;

static HELPER: OnceLock<HelperProcessFn> = OnceLock::new();

/// Installs the privileged reader. Only the first installation counts.
pub fn set_helper_process_fn(read: HelperProcessFn) {
    let _ = HELPER.set(read);
}

fn program_path(target: &str) -> Option<Arc<str>> {
    let path = target.strip_suffix(" (deleted)").unwrap_or(target);
    (!path.is_empty()).then(|| Arc::from(path))
}

/// Path and transfers of every entry, in their order.
fn restricted(entries: &[Entry]) -> Vec<(Option<Arc<str>>, Option<Transfers>)> {
    let mut read: Vec<_> = entries
        .iter()
        .map(|entry| {
            if entry.is_kernel() {
                return (None, None);
            }
            let link = std::fs::read_link(format!("/proc/{}/exe", entry.pid));
            let io = std::fs::read_to_string(format!("/proc/{}/io", entry.pid));
            (
                link.ok()
                    .and_then(|path| program_path(&path.to_string_lossy())),
                io.ok().map(|text| parse_io(&text)),
            )
        })
        .collect();
    let Some(helper) = HELPER.get() else {
        return read;
    };
    let missing: Vec<u32> = entries
        .iter()
        .zip(&read)
        .filter(|(entry, (path, io))| !entry.is_kernel() && (path.is_none() || io.is_none()))
        .map(|(entry, _)| entry.pid)
        .collect();
    if missing.is_empty() {
        return read;
    }
    for answer in helper(&missing) {
        let Ok(index) = entries.binary_search_by_key(&answer.pid, |entry| entry.pid) else {
            continue;
        };
        let (path, io) = &mut read[index];
        if path.is_none() {
            *path = answer.path.as_deref().and_then(program_path);
        }
        if io.is_none() {
            *io = answer.io.as_deref().map(parse_io);
        }
    }
    read
}

/// The open files of a process: the size of its `fd` folder, which Linux
/// gives for every process from 6.2 on. The account's own are counted before.
fn open_files(pid: u32) -> Option<u32> {
    let path = format!("/proc/{pid}/fd");
    let size = std::fs::metadata(&path).ok()?.len();
    if size > 0 {
        return u32::try_from(size).ok();
    }
    Some(std::fs::read_dir(path).ok()?.count() as u32)
}

/// How often the threads the process has now were put on a processor.
fn context_switches(pid: u32) -> u64 {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|task| {
            let text = std::fs::read_to_string(task.path().join("schedstat")).ok()?;
            text.split_whitespace().nth(2)?.parse::<u64>().ok()
        })
        .sum()
}

fn command_line(pid: u32) -> Option<Arc<str>> {
    const LONGEST: usize = 2048;
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let line = bytes
        .split(|&byte| byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    let end = line.floor_char_boundary(LONGEST);
    (!line.is_empty()).then(|| Arc::from(&line[..end]))
}

/// The processor a program is built for, from its ELF header.
fn architecture(header: &[u8; 20]) -> Option<&'static str> {
    if &header[..4] != b"\x7fELF" {
        return None;
    }
    let machine = [header[18], header[19]];
    let machine = match header[5] {
        2 => u16::from_be_bytes(machine),
        _ => u16::from_le_bytes(machine),
    };
    match machine {
        3 => Some("x86"),
        40 => Some("arm"),
        62 => Some("x64"),
        183 => Some("arm64"),
        _ => None,
    }
}

fn program_architecture(pid: u32, path: Option<&str>) -> Option<&'static str> {
    use std::io::Read;
    // Another account's program is read by its path, where that is allowed.
    let mut file = std::fs::File::open(format!("/proc/{pid}/exe"))
        .or_else(|error| path.map_or(Err(error), std::fs::File::open))
        .ok()?;
    let mut header = [0; 20];
    file.read_exact(&mut header).ok()?;
    architecture(&header)
}

/// Where the distribution's own programs are.
fn system_folder(path: &str) -> bool {
    ["/usr/", "/bin/", "/sbin/", "/lib", "/run/"]
        .iter()
        .any(|folder| path.starts_with(folder))
        && !path.starts_with("/usr/local/")
}

struct Previous {
    at: Instant,
    first_seen: Instant,
    cpu_user_ns: u64,
    cpu_kernel_ns: u64,
    io: Option<Transfers>,
    faults: u64,
    hard_faults: u64,
    /// While the row's extra counters are asked for.
    switches: Option<u64>,
    peak_threads: u32,
}

/// What stays the same while the process runs the same program.
struct Known {
    program: (String, Option<Arc<str>>),
    facts: Facts,
}

pub struct LinuxProcessSource {
    previous: HashMap<(u32, i64), Previous>,
    births: HashMap<u32, i64>,
    started: Option<Instant>,
    extra: crate::ExtraCounters,
    known: HashMap<(u32, i64), Known>,
    icons: Option<AppIcons>,
}

impl LinuxProcessSource {
    pub fn new() -> Self {
        Self {
            previous: HashMap::new(),
            births: HashMap::new(),
            started: None,
            extra: crate::ExtraCounters::Off,
            known: HashMap::new(),
            icons: None,
        }
    }

    pub(in crate::collector) fn set_icons(&mut self, icons: Option<AppIcons>) {
        self.icons = icons;
    }

    fn facts(&mut self, entry: &Entry, path: &Option<Arc<str>>) -> Facts {
        let key = (entry.pid, entry.birth);
        // A process keeps its birth through `exec`: what a new program has is
        // read again.
        if let Some(known) = self.known.get(&key)
            && known.program.0 == entry.stat.comm
            && known.program.1 == *path
        {
            return known.facts.clone();
        }
        let facts = Facts {
            command_line: command_line(entry.pid),
            architecture: program_architecture(entry.pid, path.as_deref()),
            elevated: Some(entry.uid() == 0),
        };
        self.known.insert(
            key,
            Known {
                program: (entry.stat.comm.clone(), path.clone()),
                facts: facts.clone(),
            },
        );
        facts
    }
}

impl Default for LinuxProcessSource {
    fn default() -> Self {
        Self::new()
    }
}

fn per_second(now: u64, before: u64, secs: f64) -> u64 {
    (now.saturating_sub(before) as f64 / secs).round() as u64
}

impl ProcessSource for LinuxProcessSource {
    fn sample_started(&self) -> Option<Instant> {
        self.started
    }

    fn set_extra_counters(&mut self, rows: crate::ExtraCounters) {
        self.extra = rows;
    }

    fn sample(&mut self, logical_cpus: u32, _idle: Option<f64>) -> Vec<ProcessRow> {
        self.started = Some(Instant::now());
        let entries = roster();
        let at = Instant::now();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        let accounts = accounts(&entries);
        *SESSIONS.lock().unwrap_or_else(|e| e.into_inner()) = accounts
            .iter()
            .enumerate()
            .map(|(index, &uid)| LogonSession {
                id: index as u32 + 1,
                user: account_name(uid).unwrap_or_default(),
                domain: Arc::from(""),
                current: uid == unsafe { libc::geteuid() },
                disconnected: false,
            })
            .collect();

        let births: HashMap<u32, i64> = entries.iter().map(|e| (e.pid, e.birth)).collect();
        let mut children: HashMap<u32, u32> = HashMap::new();
        for entry in &entries {
            if births
                .get(&entry.stat.ppid)
                .is_some_and(|&parent| parent <= entry.birth)
            {
                *children.entry(entry.stat.ppid).or_default() += 1;
            }
        }
        let cores = CoreReader::new();
        let capacity_ns = 1e9 * f64::from(logical_cpus.max(1));
        let tick_ns = 1_000_000_000 / clock_hz().max(1);

        let mut next = HashMap::with_capacity(entries.len());
        let mut rows = Vec::with_capacity(entries.len());
        for (entry, (path, io)) in entries.iter().zip(restricted(&entries)) {
            let (pid, stat, kernel) = (entry.pid, &entry.stat, entry.is_kernel());
            let key = (pid, entry.birth);
            let before = self.previous.get(&key);
            let secs = before
                .map(|before| at.duration_since(before.at).as_secs_f64())
                .filter(|secs| (0.001..=MAX_INTERVAL_SECS).contains(secs));
            let interval = before.zip(secs);
            let user_ns = stat.utime.saturating_mul(tick_ns);
            let kernel_ns = stat.stime.saturating_mul(tick_ns);
            let share = |now: u64, before: u64, secs: f64| {
                (now.saturating_sub(before) as f64 / (secs * capacity_ns) * 100.).clamp(0., 100.)
                    as f32
            };
            let (cpu_user, cpu_kernel) = interval.map_or((0., 0.), |(before, secs)| {
                (
                    share(user_ns, before.cpu_user_ns, secs),
                    share(kernel_ns, before.cpu_kernel_ns, secs),
                )
            });
            let moved = interval
                .and_then(|(before, secs)| Some((io?, before.io?, secs)))
                .map(|(now, before, secs)| {
                    let rate = |of: fn(&Transfers) -> u64| per_second(of(&now), of(&before), secs);
                    Transfers {
                        read: rate(|io| io.read),
                        written: rate(|io| io.written),
                        reads: rate(|io| io.reads),
                        writes: rate(|io| io.writes),
                        disk_read: rate(|io| io.disk_read),
                        disk_written: rate(|io| io.disk_written),
                    }
                });
            let peak_threads = before
                .map_or(0, |before| before.peak_threads)
                .max(stat.num_threads);

            let program = path.as_deref().and_then(|path| path.rsplit('/').next());
            let status = entry.status.as_ref();
            let resident = status.map_or(0, |status| status.vm_rss);
            let private = status
                .and_then(|status| status.rss_anon)
                .unwrap_or(resident)
                .min(resident);
            let swapped = status.map_or(0, |status| status.swap);
            let system = kernel
                || (!regular_account(entry.uid()) && path.as_deref().is_none_or(system_folder));
            let mut row = ProcessRow {
                pid,
                ppid: stat.ppid,
                create_time: ProcessBirthMs(entry.birth),
                // The kernel cuts its own name for a process to 15 bytes.
                name: program.unwrap_or(&stat.comm).into(),
                user_name: status.and_then(|status| account_name(status.uid)),
                counters_pending: status.is_none(),
                cpu: (cpu_user + cpu_kernel).min(100.),
                cpu_time: (user_ns + kernel_ns) / 1_000_000,
                suspended: matches!(stat.state, b'T' | b't'),
                session_id: accounts
                    .binary_search(&entry.uid())
                    .map_or(0, |index| index as u32 + 1),
                base_priority: stat.priority,
                threads: stat.num_threads,
                handles: if kernel {
                    0
                } else {
                    open_files(pid).unwrap_or(0)
                },
                private_ws: private,
                working_set: resident,
                commit: private + swapped,
                io_priority: io_priority(pid),
                core_limits: cores.limits(pid),
                windows_process: system,
                // The kernel's threads and the managers everything else
                // descends from: neither is part of an app.
                windows_core: kernel || pid == 1,
                non_aggregatable: match () {
                    // One row for the kernel, its threads below it.
                    _ if kernel => Some(false),
                    _ if pid == 1 || program == Some("systemd") => Some(true),
                    _ => None,
                },
                counters: ProcessCounters {
                    cpu_user_time: user_ns / 1_000_000,
                    cpu_kernel_time: kernel_ns / 1_000_000,
                    virtual_size: status.map_or(0, |status| status.vm_size),
                    peak_working_set: status.map_or(0, |status| status.vm_hwm),
                    page_faults: (stat.minflt + stat.majflt).min(u64::from(u32::MAX)) as u32,
                    io_read_total: io.map_or(0, |io| io.read),
                    io_write_total: io.map_or(0, |io| io.written),
                    ..Default::default()
                },
                ..Default::default()
            };
            if let Some(moved) = moved {
                row.io_read = moved.read;
                row.io_write = moved.written;
                row.disk_read = Some(moved.disk_read);
                row.disk_write = Some(moved.disk_written);
            }
            let mut switches = None;
            if self.extra.covers(pid) {
                let total = context_switches(pid);
                switches = Some(total);
                let faults = stat.minflt + stat.majflt;
                row.extra = Some(Box::new(ProcessExtra {
                    cpu_kernel,
                    cpu_user,
                    shared_ws: resident - private,
                    peak_virtual_size: status.map_or(0, |status| status.vm_peak),
                    hard_faults: stat.majflt.min(u64::from(u32::MAX)) as u32,
                    page_fault_rate: interval
                        .map_or(0, |(before, secs)| per_second(faults, before.faults, secs)),
                    hard_fault_rate: interval.map_or(0, |(before, secs)| {
                        per_second(stat.majflt, before.hard_faults, secs)
                    }),
                    context_switch_rate: interval
                        .and_then(|(before, secs)| Some(per_second(total, before.switches?, secs)))
                        .unwrap_or(0),
                    context_switches: total,
                    io_read_ops: moved.map_or(0, |io| io.reads),
                    io_write_ops: moved.map_or(0, |io| io.writes),
                    io_read_ops_total: io.map_or(0, |io| io.reads),
                    io_write_ops_total: io.map_or(0, |io| io.writes),
                    disk_read_total: io.map(|io| io.disk_read),
                    disk_write_total: io.map(|io| io.disk_written),
                    peak_threads,
                    children: children.get(&pid).copied().unwrap_or(0),
                    runtime: u64::try_from(now_ms - entry.birth).ok(),
                    ..Default::default()
                }));
                row.facts = self.facts(entry, &path);
            }
            row.path = path;
            next.insert(
                key,
                Previous {
                    at,
                    first_seen: self
                        .previous
                        .get(&key)
                        .map_or(self.started.unwrap_or(at), |before| before.first_seen),
                    cpu_user_ns: user_ns,
                    cpu_kernel_ns: kernel_ns,
                    io,
                    faults: stat.minflt + stat.majflt,
                    hard_faults: stat.majflt,
                    switches,
                    peak_threads,
                },
            );
            rows.push(row);
        }
        self.known.retain(|key, _| next.contains_key(key));
        self.previous = next;
        self.births = births;
        if let Some(icons) = &self.icons {
            icons.assign(&mut rows);
        }
        rows
    }

    fn cycle_usage(&self) -> Option<&CycleUsage> {
        None
    }

    /// Wayland shows no program another's windows; the apps are known by how
    /// the desktop started them (`linux_icons`).
    fn taskbar_windows(&self) -> Vec<super::super::TaskbarWindow> {
        Vec::new()
    }

    fn instance(&self, pid: u32) -> Option<(NtBirthTicks, bool, Instant)> {
        let birth = *self.births.get(&pid)?;
        let first_seen = self.previous.get(&(pid, birth))?.first_seen;
        Some((ProcessBirthMs(birth).to_ticks(), false, first_seen))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_gives_private_resident_and_swapped_memory() {
        let status = parse_status(
            "Name:\tchrome\nUid:\t1000\t1000\t1000\t1000\nVmPeak:\t 9500000 kB\n\
             VmHWM:\t  400000 kB\nVmRSS:\t  300000 kB\nRssAnon:\t  100000 kB\n\
             RssFile:\t  190000 kB\nVmSize:\t 9000000 kB\nVmSwap:\t  2000 kB\n",
        );
        assert_eq!(status.uid, 1000);
        assert_eq!(status.vm_rss, 300_000 * 1024);
        assert_eq!(status.rss_anon, Some(100_000 * 1024));
        assert_eq!(status.vm_hwm, 400_000 * 1024);
        assert_eq!(status.vm_peak, 9_500_000 * 1024);
        assert_eq!(status.swap, 2_000 * 1024);
        // A kernel thread has no memory lines at all.
        let kernel = parse_status("Name:\tkworker/0:1\nUid:\t0\t0\t0\t0\nThreads:\t1\n");
        assert_eq!((kernel.vm_rss, kernel.rss_anon), (0, None));
    }

    #[test]
    fn transfers_tell_the_disk_from_the_cache() {
        let io = parse_io(
            "rchar: 5000\nwchar: 700\nsyscr: 12\nsyscw: 3\nread_bytes: 4096\n\
             write_bytes: 8192\ncancelled_write_bytes: 4096\n",
        );
        assert_eq!(
            io,
            Transfers {
                read: 5000,
                written: 700,
                reads: 12,
                writes: 3,
                disk_read: 4096,
                disk_written: 4096,
            }
        );
    }

    #[test]
    fn a_programs_header_names_its_processor() {
        let mut header = [0; 20];
        header[..4].copy_from_slice(b"\x7fELF");
        (header[5], header[18]) = (1, 62);
        assert_eq!(architecture(&header), Some("x64"));
        (header[5], header[18], header[19]) = (2, 0, 183);
        assert_eq!(architecture(&header), Some("arm64"));
        header[0] = b'#';
        assert_eq!(architecture(&header), None);
    }

    #[test]
    fn the_own_process_is_measured() {
        let mut source = LinuxProcessSource::new();
        source.set_extra_counters(crate::ExtraCounters::All);
        source.sample(1, None);
        let spent = Instant::now();
        while spent.elapsed().as_millis() < 120 {
            std::hint::black_box(spent);
        }
        let rows = source.sample(1, None);
        let own = rows.iter().find(|row| row.pid == std::process::id());
        let own = own.expect("the test itself");
        assert!(own.cpu > 0. && own.private_ws > 0 && own.handles > 0);
        assert!(own.disk_read.is_some() && own.path.is_some());
        let extra = own.extra.as_ref().unwrap();
        assert!(extra.context_switches > 0 && extra.runtime.is_some());
        assert!(own.facts.architecture.is_some() && own.facts.command_line.is_some());
        let (birth, _, _) = source.instance(own.pid).unwrap();
        assert_eq!(birth.to_birth_ms(), own.create_time);
    }
}
