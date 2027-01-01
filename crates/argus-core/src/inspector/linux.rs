//! What a process has open, loaded and running, from `/proc`. Nothing here
//! can block, so it is read in place, or by the privileged helper where the
//! kernel refuses this account.
use super::{Entry, Kind, MAX_ENTRIES, Report, Request};
use crate::actions::ActionError;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::sync::OnceLock;

fn refused(error: std::io::Error) -> ActionError {
    match error.kind() {
        ErrorKind::PermissionDenied => ActionError::AccessDenied,
        ErrorKind::NotFound => ActionError::NotFound,
        _ => ActionError::Failed,
    }
}

/// Whether the PID is still the process asked about.
fn same(request: Request) -> bool {
    request.create_time.0 > 0
        && crate::procfs::birth_ms_of(request.pid) == Some(request.create_time.0)
}

/// What a descriptor is, by the name the kernel links it to: a file, or a
/// kind and what tells it from others, as in `socket:[8213]`,
/// `anon_inode:[eventfd]` and `pipe:[91]`.
fn described(target: &str) -> (&str, Option<&str>) {
    if target.starts_with('/') {
        let kind = if target.starts_with("/dev/") {
            "device"
        } else if target.starts_with("/memfd:") {
            "memfd"
        } else {
            "file"
        };
        return (kind, Some(target));
    }
    let Some((kind, name)) = target.split_once(':') else {
        return (target, None);
    };
    let name = name.trim_matches(['[', ']']);
    if kind == "anon_inode" {
        (name, None)
    } else {
        (kind, Some(name))
    }
}

/// How it was opened, from the octal `flags` of `fdinfo`: 0 to read, 1 to
/// write, 2 for both.
fn access(info: &str) -> Option<u32> {
    let flags = info.lines().find_map(|line| line.strip_prefix("flags:"))?;
    let flags = u32::from_str_radix(flags.trim(), 8).ok()?;
    Some(flags & libc::O_ACCMODE as u32)
}

/// An open file: its number, what the kernel links it to, and how it was
/// opened (`access`).
pub type Descriptor = (u64, String, Option<u32>);
/// The open files of a process, and whether some were left out.
pub type Descriptors = (Vec<Descriptor>, bool);

/// Reads what the kernel tells only root of other accounts' processes, for
/// the PID that started at the given clock tick. None while the privileged
/// helper is absent or refuses.
#[derive(Clone, Copy)]
pub struct HelperInspection {
    pub descriptors: fn(u32, u64) -> Option<Descriptors>,
    /// The lines of `maps` that name a file.
    pub maps: fn(u32, u64) -> Option<String>,
}
static HELPER: OnceLock<HelperInspection> = OnceLock::new();

/// Installs the reader. Only the first installation counts.
pub fn set_helper_inspection(helper: HelperInspection) {
    let _ = HELPER.set(helper);
}

/// What was read here, or what the helper reads where this account may not.
fn or_helper<T>(
    request: Request,
    read: Result<T, ActionError>,
    ask: impl FnOnce(&HelperInspection, u64) -> Option<T>,
) -> Result<T, ActionError> {
    let Err(ActionError::AccessDenied) = read else {
        return read;
    };
    // The tick is another process's if the PID was reused, which `query` sees.
    crate::procfs::start_ticks_of(request.pid)
        .and_then(|start| ask(HELPER.get()?, start))
        .ok_or(ActionError::AccessDenied)
}

fn open_files(pid: u32) -> Result<Descriptors, ActionError> {
    let folder = format!("/proc/{pid}");
    let mut numbers: Vec<u64> = std::fs::read_dir(format!("{folder}/fd"))
        .map_err(refused)?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    numbers.sort_unstable();
    let files = numbers.into_iter().filter_map(|value| {
        // None when it was closed meanwhile.
        let target = std::fs::read_link(format!("{folder}/fd/{value}")).ok()?;
        let access = std::fs::read_to_string(format!("{folder}/fdinfo/{value}"))
            .ok()
            .and_then(|info| access(&info));
        Some((value, target.to_string_lossy().into_owned(), access))
    });
    Ok((files.collect(), false))
}

fn descriptors(report: &mut Report, files: bool) -> Result<(), ActionError> {
    let request = report.request;
    let (mut open, truncated) = or_helper(request, open_files(request.pid), |helper, start| {
        (helper.descriptors)(request.pid, start)
    })?;
    report.incomplete = truncated;
    open.sort_unstable_by_key(|(value, ..)| *value);
    for (value, target, access) in open {
        let (kind, name) = described(&target);
        let entry = if !files {
            Entry::Handle {
                value,
                object_type: Some(kind.to_owned()),
                // What has no name at all, unlike one that cannot be read.
                name: Some(name.unwrap_or_default().to_owned()),
                access: access.unwrap_or(0),
            }
        } else if kind == "file" {
            Entry::File {
                value,
                path: name.map(str::to_owned),
                access,
            }
        } else {
            continue;
        };
        if report.entries.len() == MAX_ENTRIES {
            report.incomplete = true;
            break;
        }
        report.entries.push(entry);
    }
    Ok(())
}

/// The programs and libraries of `maps`, each from its first page to its
/// last: files with a part that runs.
fn modules(maps: &str) -> Vec<Entry> {
    let mut mapped: BTreeMap<&str, (u64, u64, bool)> = BTreeMap::new();
    for line in maps.lines() {
        let mut fields = line.splitn(6, ' ');
        let (Some(range), Some(rights)) = (fields.next(), fields.next()) else {
            continue;
        };
        let path = fields.nth(3).unwrap_or("").trim_start();
        let range = range.split_once('-').and_then(|(from, to)| {
            Some((
                u64::from_str_radix(from, 16).ok()?,
                u64::from_str_radix(to, 16).ok()?,
            ))
        });
        let Some((from, to)) = range.filter(|_| path.starts_with('/')) else {
            continue;
        };
        let module = mapped.entry(path).or_insert((from, to, false));
        module.0 = module.0.min(from);
        module.1 = module.1.max(to);
        module.2 |= rights.contains('x');
    }
    let mut modules: Vec<_> = mapped.into_iter().filter(|(_, m)| m.2).collect();
    modules.sort_by_key(|(_, module)| module.0);
    modules
        .into_iter()
        .map(|(path, (from, to, _))| Entry::Module {
            base: from,
            size: u32::try_from(to - from).ok(),
            path: Some(path.to_owned()),
        })
        .collect()
}

/// A thread from its `stat` and `status`.
fn thread(tid: u32, stat: &str, status: &str, tick_ms: u64) -> Option<Entry> {
    // The name, in brackets, can have spaces and brackets of its own.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    let switches: u64 = status
        .lines()
        .filter_map(|line| {
            line.split_once("ctxt_switches:")?
                .1
                .trim()
                .parse::<u64>()
                .ok()
        })
        .sum();
    Some(Entry::Thread {
        tid,
        start: 0,
        priority: fields.get(15)?.parse().ok()?,
        state: u32::from(fields.first()?.chars().next()?),
        wait_reason: 0,
        cpu_ms: ticks * tick_ms,
        switches: u32::try_from(switches).unwrap_or(u32::MAX),
    })
}

fn threads(report: &mut Report) -> Result<(), ActionError> {
    let folder = format!("/proc/{}/task", report.request.pid);
    let mut tids: Vec<u32> = std::fs::read_dir(&folder)
        .map_err(refused)?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    tids.sort_unstable();
    report.incomplete = tids.len() > MAX_ENTRIES;
    // SAFETY: asks for a constant of the system.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    report
        .entries
        .extend(tids.into_iter().take(MAX_ENTRIES).filter_map(|tid| {
            let stat = std::fs::read_to_string(format!("{folder}/{tid}/stat")).ok()?;
            let status = std::fs::read_to_string(format!("{folder}/{tid}/status")).ok()?;
            thread(tid, &stat, &status, 1000 / per_second)
        }));
    Ok(())
}

pub fn query(request: Request) -> Report {
    let mut report = Report {
        request,
        ..Default::default()
    };
    let read = if !same(request) {
        Err(ActionError::NotFound)
    } else {
        match request.kind {
            Kind::Handles => descriptors(&mut report, false),
            Kind::Files => descriptors(&mut report, true),
            Kind::Modules => or_helper(
                request,
                std::fs::read_to_string(format!("/proc/{}/maps", request.pid)).map_err(refused),
                |helper, start| (helper.maps)(request.pid, start),
            )
            .map(|maps| report.entries = modules(&maps)),
            Kind::Threads => threads(&mut report),
        }
    };
    // It ended, and its PID may be another's by now.
    let read = read.and_then(|()| same(request).then_some(()).ok_or(ActionError::NotFound));
    if let Err(error) = read {
        report.entries.clear();
        report.error = Some(error);
        report.incomplete = true;
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProcessBirthMs;

    #[test]
    fn descriptors_go_by_what_they_are() {
        assert_eq!(described("/etc/hosts"), ("file", Some("/etc/hosts")));
        assert_eq!(described("/dev/null"), ("device", Some("/dev/null")));
        assert_eq!(described("socket:[82]"), ("socket", Some("82")));
        assert_eq!(described("anon_inode:[eventfd]"), ("eventfd", None));
        assert_eq!(access("pos:\t0\nflags:\t02100002\nmnt_id:\t9\n"), Some(2));
    }

    #[test]
    fn a_module_spans_its_parts_and_data_files_are_none() {
        let maps = "1000-2000 r--p 00000000 08:01 5    /usr/lib/a b.so\n\
                    2000-5000 r-xp 00001000 08:01 5    /usr/lib/a b.so\n\
                    7000-8000 r--p 00000000 08:01 6    /usr/share/data.bin\n\
                    9000-a000 rw-p 00000000 00:00 0    [heap]\n";
        let modules = modules(maps);
        assert!(matches!(
            modules.as_slice(),
            [Entry::Module { base: 0x1000, size: Some(0x4000), path: Some(path) }]
                if path == "/usr/lib/a b.so"
        ));
    }

    #[test]
    fn a_thread_is_read_past_its_name() {
        let stat = "7 (a) b) S 1 1 1 0 -1 4194560 1 0 0 0 12 3 0 0 20 0 1 0 5 0 0";
        let status = "voluntary_ctxt_switches:\t4\nnonvoluntary_ctxt_switches:\t2\n";
        assert!(matches!(
            thread(7, stat, status, 10),
            Some(Entry::Thread {
                tid: 7,
                priority: 20,
                state: 83,
                cpu_ms: 150,
                switches: 6,
                ..
            })
        ));
    }

    #[test]
    fn what_this_account_may_not_read_comes_from_the_helper() {
        let request = |kind| Request {
            pid: 1,
            create_time: ProcessBirthMs::from_raw(crate::procfs::birth_ms_of(1).unwrap_or(0)),
            kind,
        };
        // Root, and a container of this account, read the first process.
        if std::fs::read_dir("/proc/1/fd").is_ok() || request(Kind::Files).create_time.0 == 0 {
            return;
        }
        let denied = |kind| matches!(query(request(kind)).error, Some(ActionError::AccessDenied));
        assert!(denied(Kind::Handles) && denied(Kind::Modules));
        set_helper_inspection(HelperInspection {
            descriptors: |pid, start| {
                assert_eq!(crate::procfs::start_ticks_of(pid), Some(start));
                let socket = (9, "socket:[82]".to_owned(), Some(2));
                Some((vec![socket, (3, "/etc/hosts".to_owned(), None)], true))
            },
            maps: |_, _| Some("1000-2000 r-xp 00000000 08:01 5    /usr/lib/a.so".to_owned()),
        });
        let report = query(request(Kind::Handles));
        assert!(report.incomplete && report.error.is_none());
        assert!(matches!(
            report.entries.as_slice(),
            [
                Entry::Handle { value: 3, .. },
                Entry::Handle {
                    value: 9,
                    access: 2,
                    ..
                }
            ]
        ));
        assert_eq!(query(request(Kind::Files)).entries.len(), 1);
        assert!(matches!(
            query(request(Kind::Modules)).entries.as_slice(),
            [Entry::Module { base: 0x1000, .. }]
        ));
    }

    #[test]
    fn the_test_reads_itself_and_not_another_birth() {
        let pid = std::process::id();
        let birth = crate::procfs::birth_ms_of(pid).unwrap();
        for kind in Kind::ALL {
            let request = |birth| Request {
                pid,
                create_time: ProcessBirthMs::from_raw(birth),
                kind,
            };
            let report = query(request(birth));
            assert!(report.error.is_none(), "{kind:?}");
            assert!(
                kind == Kind::Files || !report.entries.is_empty(),
                "{kind:?}"
            );
            let report = query(request(birth + 1000));
            assert!(report.error.is_some() && report.entries.is_empty());
        }
    }
}
