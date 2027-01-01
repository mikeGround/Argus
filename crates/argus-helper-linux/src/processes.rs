//! What the daemon reads of processes, and what it changes of them.

use std::collections::HashSet;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use argus_helper_linux::MAX_CORE_WORDS;
use serde_json::{Value, json};

use crate::reply::{errno_failure, failure};

/// `PF_KTHREAD` in `/proc/<pid>/stat` field 9.
const PF_KTHREAD: u64 = 0x0020_0000;

/// The `exe` link and the `io` file of the given processes.
pub fn read(pids: &[Value]) -> Value {
    let rows: Vec<Value> = pids
        .iter()
        .filter_map(Value::as_u64)
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u64)
        .filter_map(|pid| {
            let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .map(|path| path.to_string_lossy().into_owned());
            let io = std::fs::read_to_string(format!("/proc/{pid}/io")).ok();
            (exe.is_some() || io.is_some()).then(|| json!({ "pid": pid, "exe": exe, "io": io }))
        })
        .collect();
    json!({ "ok": true, "rows": rows })
}

/// The first process of each of the sockets, by inode.
pub fn socket_owners(inodes: &[Value]) -> Value {
    let mut wanted: HashSet<u64> = inodes
        .iter()
        .filter_map(Value::as_u64)
        .filter(|inode| *inode != 0)
        .collect();
    let mut owners = Vec::new();
    for process in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        if wanted.is_empty() {
            break;
        }
        let name = process.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        for file in std::fs::read_dir(process.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let inode = std::fs::read_link(file.path()).ok().and_then(|link| {
                let number = link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
                number.parse::<u64>().ok()
            });
            if let Some(inode) = inode
                && wanted.remove(&inode)
            {
                owners.push(json!([inode, pid]));
            }
        }
    }
    json!({ "ok": true, "owners": owners })
}

/// `(start ticks, flags)` from `/proc/<pid>/stat`.
pub(crate) fn stat_of(pid: i64) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may hold spaces and parentheses: fields start after
    // the last ')'. Field 3 (state) is the first after it.
    let rest = &text[text.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let flags = fields.get(9 - 3)?.parse().ok()?;
    let start = fields.get(22 - 3)?.parse().ok()?;
    Some((start, flags))
}

/// A process that may be acted on, held so that its pid cannot come to mean
/// another one before the action.
struct Target {
    pid: libc::pid_t,
    fd: OwnedFd,
}

impl Target {
    /// Not pid 1, not this daemon, not a kernel thread, and still the instance
    /// that started at `start`.
    fn open(pid: i64, start: i64) -> Result<Self, Value> {
        if pid <= 1 || pid > i64::from(i32::MAX) || pid == i64::from(std::process::id()) {
            return Err(failure("refused"));
        }
        let pid = pid as libc::pid_t;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return Err(match error.raw_os_error() {
                Some(libc::ESRCH) => failure("stale"),
                _ => errno_failure(&error),
            });
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
        // Read once the process is held: what matches now is the held one.
        let Some((actual, flags)) = stat_of(i64::from(pid)) else {
            return Err(failure("stale"));
        };
        if flags & PF_KTHREAD != 0 {
            return Err(failure("refused"));
        }
        if i64::try_from(actual).ok() != Some(start) {
            return Err(failure("stale"));
        }
        Ok(Self { pid, fd })
    }
}

pub fn signal(pid: i64, start: i64, signal: i64) -> Value {
    let signal = match i32::try_from(signal) {
        Ok(signal @ (libc::SIGTERM | libc::SIGKILL | libc::SIGSTOP | libc::SIGCONT)) => signal,
        _ => return failure("refused"),
    };
    let target = match Target::open(pid, start) {
        Ok(target) => target,
        Err(reply) => return reply,
    };
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            target.fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if sent == 0 {
        json!({ "ok": true })
    } else {
        errno_failure(&std::io::Error::last_os_error())
    }
}

/// Runs `set` on every thread of the process, and again for those started
/// meanwhile: a new thread takes over what its creator had.
fn each_task(pid: i64, start: i64, mut set: impl FnMut(libc::pid_t) -> bool) -> Value {
    let target = match Target::open(pid, start) {
        Ok(target) => target,
        Err(reply) => return reply,
    };
    let mut done = HashSet::new();
    for _ in 0..4 {
        let tasks = match std::fs::read_dir(format!("/proc/{}/task", target.pid)) {
            Ok(tasks) => tasks,
            Err(error) => return errno_failure(&error),
        };
        let mut found = false;
        for task in tasks.flatten() {
            let name = task.file_name();
            let Some(tid) = name.to_str().and_then(|name| name.parse().ok()) else {
                continue;
            };
            if !done.insert(tid) {
                continue;
            }
            found = true;
            if !set(tid) {
                let error = std::io::Error::last_os_error();
                // A thread may end on its own; the process may not.
                if error.raw_os_error() != Some(libc::ESRCH) || tid == target.pid {
                    return errno_failure(&error);
                }
            }
        }
        if !found {
            break;
        }
    }
    json!({ "ok": true })
}

/// Sets the nice value of every thread: on Linux each has its own.
pub fn renice(pid: i64, start: i64, nice: i64) -> Value {
    if !(-20..=19).contains(&nice) {
        return failure("refused");
    }
    each_task(pid, start, |tid| unsafe {
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice as libc::c_int) == 0
    })
}

const IOPRIO_WHO_PROCESS: libc::c_int = 1;
/// The `ioprio` values Argus offers: none of its own, the last best-effort
/// level, and the idle class. Never the real-time class, which can starve
/// everything else of the disk.
const IO_PRIORITIES: [i64; 3] = [0, (2 << 13) | 7, 3 << 13];

pub fn set_io_priority(pid: i64, start: i64, priority: i64) -> Value {
    if !IO_PRIORITIES.contains(&priority) {
        return failure("refused");
    }
    each_task(pid, start, |tid| unsafe {
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            tid,
            priority as libc::c_int,
        ) == 0
    })
}

/// Keeps every thread to the processors of `words`, 64 to each.
pub fn set_cores(pid: i64, start: i64, words: &[Value]) -> Value {
    let mut mask = [0u64; MAX_CORE_WORDS];
    if words.len() > mask.len() {
        return failure("invalid");
    }
    for (to, word) in mask.iter_mut().zip(words) {
        let Some(word) = word.as_u64() else {
            return failure("invalid");
        };
        *to = word;
    }
    if mask.iter().all(|word| *word == 0) {
        return failure("refused");
    }
    each_task(pid, start, |tid| unsafe {
        libc::sched_setaffinity(tid, size_of_val(&mask), mask.as_ptr().cast()) == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleeper() -> (std::process::Child, i64, i64) {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = i64::from(child.id());
        let start = stat_of(pid).unwrap().0 as i64;
        (child, pid, start)
    }

    #[test]
    fn a_process_is_only_touched_while_its_start_time_matches() {
        let (mut child, pid, start) = sleeper();
        assert_eq!(signal(pid, start + 1, 15)["error"], "stale");
        assert_eq!(renice(pid, start + 1, 5)["error"], "stale");
        assert_eq!(renice(pid, start, 5)["ok"], true);
        assert_eq!(
            unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as u32) },
            5
        );
        assert_eq!(signal(pid, start, 15)["ok"], true);
        child.wait().unwrap();
        assert_eq!(signal(pid, start, 15)["error"], "stale");
    }

    #[test]
    fn kernel_threads_the_first_process_and_the_daemon_are_refused() {
        // kthreadd is pid 2 outside a container.
        if let Some((start, flags)) = stat_of(2)
            && flags & PF_KTHREAD != 0
        {
            assert_eq!(signal(2, start as i64, 15)["error"], "refused");
        }
        for pid in [-1, 0, 1, i64::from(std::process::id()), i64::MAX] {
            assert_eq!(signal(pid, 0, 9)["error"], "refused");
        }
    }

    #[test]
    fn other_signals_and_priorities_are_refused() {
        let (mut child, pid, start) = sleeper();
        for number in [0, 1, 2, 10, 64, i64::MAX] {
            assert_eq!(signal(pid, start, number)["error"], "refused");
        }
        assert_eq!(renice(pid, start, -21)["error"], "refused");
        assert_eq!(renice(pid, start, 20)["error"], "refused");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn io_priority_and_cores_are_set_within_what_argus_offers() {
        let (mut child, pid, start) = sleeper();
        let idle = 3 << 13;
        assert_eq!(set_io_priority(pid, start + 1, idle)["error"], "stale");
        assert_eq!(set_io_priority(pid, start, idle)["ok"], true);
        let now = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, pid) };
        assert_eq!(now, idle);
        // Real time, and the best-effort levels above the usual one.
        for value in [1 << 13, 2 << 13, -1, i64::MAX] {
            assert_eq!(set_io_priority(pid, start, value)["error"], "refused");
        }

        let mut allowed = [0u64; MAX_CORE_WORDS];
        let size = size_of_val(&allowed);
        let read = |mask: &mut [u64; MAX_CORE_WORDS]| unsafe {
            libc::sched_getaffinity(pid as libc::pid_t, size, mask.as_mut_ptr().cast())
        };
        assert_eq!(read(&mut allowed), 0);
        let word = allowed.iter().position(|word| *word != 0).unwrap();
        let mut one = vec![0u64; word + 1];
        one[word] = 1 << allowed[word].trailing_zeros();
        let words: Vec<Value> = one.iter().map(|word| json!(word)).collect();
        assert_eq!(set_cores(pid, start + 1, &words)["error"], "stale");
        assert_eq!(set_cores(pid, start, &words)["ok"], true);
        assert_eq!(read(&mut allowed), 0);
        assert_eq!(allowed[..=word], one[..]);

        assert_eq!(set_cores(pid, start, &[])["error"], "refused");
        assert_eq!(set_cores(pid, start, &[json!(0)])["error"], "refused");
        assert_eq!(set_cores(pid, start, &[json!(-1)])["error"], "invalid");
        let many = vec![json!(1); MAX_CORE_WORDS + 1];
        assert_eq!(set_cores(pid, start, &many)["error"], "invalid");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_socket_is_found_by_its_inode() {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let link = std::fs::read_link(format!("/proc/self/fd/{}", socket.as_raw_fd())).unwrap();
        let link = link.to_str().unwrap();
        let inode: u64 = link["socket:[".len()..link.len() - 1].parse().unwrap();
        let reply = socket_owners(&[json!(inode), json!(0), json!("x")]);
        assert_eq!(reply["owners"], json!([[inode, std::process::id()]]));
    }

    #[test]
    fn the_transfers_come_as_the_kernel_writes_them() {
        let reply = read(&[json!(std::process::id()), json!(0), json!(-4)]);
        let rows = reply["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0]["io"].as_str().unwrap().contains("read_bytes:"));
        assert!(rows[0]["exe"].is_string());
    }
}
