//! Process actions on Linux.
//!
//! Every operation names an instance (pid and birth time). The process is
//! pinned with a pidfd before its birth is compared, so a signal can never
//! reach another process that took the pid over in between. Priorities and
//! the affinity belong to threads on Linux: they are set on every task.

use std::collections::HashSet;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use super::{
    ActionError, InstancePolicy, Priority, TreeKillReport, essential_image, permit_termination,
};
use crate::hardware::linux::{cpu_list, processor_place};
use crate::identity::{BirthTime, ProcessBirthMs};
use crate::process::{CoreChange, CoreLimits, IoPriority, MemoryPriority, Processors};

/// A change to a process that this account was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrivilegedChange {
    Signal(i32),
    Nice(i32),
    /// The kernel's `ioprio` value.
    IoPriority(i32),
    /// The affinity, 64 processors to a word.
    Cores(Vec<u64>),
}

/// Asks the privileged helper to make a change to the process `pid` that
/// started at the given clock ticks, and reports whether it did.
pub type PrivilegedChangeFn = fn(u32, u64, &PrivilegedChange) -> bool;

static PRIVILEGED_CHANGE: std::sync::OnceLock<PrivilegedChangeFn> = std::sync::OnceLock::new();

/// Installs the way to the helper. Only the first installation counts.
pub fn set_privileged_change_fn(f: PrivilegedChangeFn) {
    let _ = PRIVILEGED_CHANGE.set(f);
}

impl Priority {
    /// Negative values need root or `CAP_SYS_NICE`: without the helper the
    /// classes above normal are refused rather than quietly clamped.
    fn nice(self) -> libc::c_int {
        match self {
            Priority::Idle => 19,
            Priority::BelowNormal => 10,
            Priority::Normal => 0,
            Priority::AboveNormal => -5,
            Priority::High => -10,
            Priority::Realtime => -20,
        }
    }

    fn from_nice(nice: libc::c_int) -> Self {
        if nice <= -16 {
            Priority::Realtime
        } else if nice <= -8 {
            Priority::High
        } else if nice < 0 {
            Priority::AboveNormal
        } else if nice == 0 {
            Priority::Normal
        } else if nice <= 14 {
            Priority::BelowNormal
        } else {
            Priority::Idle
        }
    }
}

fn linux_last_errno() -> libc::c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn linux_clear_errno() {
    unsafe { *libc::__errno_location() = 0 };
}

fn linux_from_errno(errno: libc::c_int) -> ActionError {
    // `ActionError::Os` carries a Windows code, so a raw errno would be
    // misread there.
    match errno {
        libc::EPERM | libc::EACCES => ActionError::AccessDenied,
        libc::ESRCH => ActionError::NotFound,
        _ => ActionError::Failed,
    }
}

/// The birth time (Unix ms) of the process instance currently carrying
/// `pid`, from `btime` plus `/proc/<pid>/stat` starttime. This is the
/// Linux counterpart of the `GetProcessTimes` read the Windows verify
/// path uses, and the same computation the collector uses.
pub fn process_birth_ms(pid: u32) -> Result<ProcessBirthMs, ActionError> {
    crate::procfs::birth_ms_of(pid)
        .map(ProcessBirthMs::from_raw)
        .ok_or(ActionError::NotFound)
}

/// A process instance that was checked to be the one asked for.
struct Target {
    pid: u32,
    /// When it started, in clock ticks: how the helper knows the instance.
    start: u64,
    /// Absent on kernels before 5.3, where signals go by pid.
    fd: Option<OwnedFd>,
}

impl Target {
    fn open(pid: u32, create_time: ProcessBirthMs) -> Result<Self, ActionError> {
        let policy = InstancePolicy::from_birth(create_time)?;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        let fd = if fd >= 0 {
            Some(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
        } else if linux_last_errno() == libc::ESRCH {
            return Err(ActionError::NotFound);
        } else {
            None
        };
        // After the pidfd is held: from here on it is this instance or none.
        let start = crate::procfs::start_ticks_of(pid).ok_or(ActionError::NotFound)?;
        let birth = crate::procfs::birth_ms_from_boot(start).ok_or(ActionError::NotFound)?;
        if policy.matches(ProcessBirthMs::from_raw(birth)) {
            Ok(Self { pid, start, fd })
        } else {
            Err(ActionError::NotFound)
        }
    }

    /// Another user's process, or more than this account may give its own:
    /// the helper, when installed, may make the change.
    fn privileged(&self, errno: libc::c_int, change: &PrivilegedChange) -> bool {
        matches!(errno, libc::EPERM | libc::EACCES)
            && PRIVILEGED_CHANGE
                .get()
                .is_some_and(|ask| ask(self.pid, self.start, change))
    }

    fn signal(&self, signal: libc::c_int) -> Result<(), ActionError> {
        let sent = match &self.fd {
            Some(fd) => unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                ) as libc::c_int
            },
            None => unsafe { libc::kill(self.pid as libc::pid_t, signal) },
        };
        if sent == 0 {
            return Ok(());
        }
        let errno = linux_last_errno();
        if self.privileged(errno, &PrivilegedChange::Signal(signal)) {
            return Ok(());
        }
        crate::diagnostics::warn(
            "process action signal",
            format!("errno={errno}; pid={}; signal={signal}", self.pid),
        );
        Err(linux_from_errno(errno))
    }

    /// Runs `set` on every thread, or has the helper make the same `change`.
    fn change_tasks(
        &self,
        what: &'static str,
        change: &PrivilegedChange,
        set: impl FnMut(libc::pid_t) -> bool,
    ) -> Result<(), ActionError> {
        let Err(errno) = self.each_task(set) else {
            return Ok(());
        };
        if self.privileged(errno, change) {
            return Ok(());
        }
        crate::diagnostics::warn(what, format!("errno={errno}; pid={}", self.pid));
        Err(linux_from_errno(errno))
    }

    /// Runs `set` on every thread, and again for those started meanwhile: a
    /// new thread takes over what its creator had. Returns the first errno.
    fn each_task(&self, mut set: impl FnMut(libc::pid_t) -> bool) -> Result<(), libc::c_int> {
        let mut done = HashSet::new();
        for _ in 0..4 {
            let mut found = false;
            let tasks = std::fs::read_dir(format!("/proc/{}/task", self.pid))
                .map_err(|error| error.raw_os_error().unwrap_or(libc::ESRCH))?;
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
                    match linux_last_errno() {
                        // The thread ended on its own.
                        libc::ESRCH if tid != self.pid as libc::pid_t => {}
                        errno => return Err(errno),
                    }
                }
            }
            if !found {
                break;
            }
        }
        Ok(())
    }
}

fn linux_refuse_system_or_self(pid: u32) -> Result<(), ActionError> {
    // pid 0 does not exist on Linux; pid 1 (systemd) has no
    // recoverable stall, and acting on Argus itself is refused on
    // Windows too.
    if pid == 0 || pid == 1 || pid == std::process::id() {
        Err(ActionError::Refused)
    } else {
        Ok(())
    }
}

fn linux_get_nice(pid: u32) -> Result<libc::c_int, ActionError> {
    linux_clear_errno();
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
    // -1 is a valid nice value; only an error when errno was set.
    if nice == -1 && linux_last_errno() != 0 {
        Err(linux_from_errno(linux_last_errno()))
    } else {
        Ok(nice)
    }
}

fn linux_image_name(pid: u32) -> Option<String> {
    if let Ok(target) = std::fs::read_link(format!("/proc/{pid}/exe")) {
        let text = target.to_string_lossy();
        let text = text.strip_suffix(" (deleted)").unwrap_or(&text);
        let base = text.rsplit('/').next().unwrap_or_default();
        if !base.is_empty() {
            return Some(base.to_owned());
        }
    }
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    crate::procfs::parse_stat(&text)
        .map(|stat| stat.comm)
        .filter(|comm| !comm.is_empty())
}

/// Whether the instance at `pid` is one whose stall or end cannot be
/// undone from Argus. Linux has no `IsProcessCritical`; the pid 0/1
/// floor plus the `essential_image` names are the guard, and a
/// process whose image cannot be read is `CriticalityUnknown`, never
/// permitted (the Windows rule that a failed check never authorizes
/// the operation).
fn linux_criticality(pid: u32) -> Result<bool, ActionError> {
    if pid == 0 || pid == 1 {
        return Ok(true);
    }
    match linux_image_name(pid) {
        Some(name) => Ok(essential_image(&name)),
        None => Err(ActionError::CriticalityUnknown),
    }
}

/// Direct children of every pid, from one `/proc` roster pass of
/// `stat` ppids (ppid -> children pids).
fn linux_children_map() -> std::collections::HashMap<u32, Vec<u32>> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let Ok(read) = std::fs::read_dir("/proc") else {
        return children;
    };
    for entry in read.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        if let Some(stat) = crate::procfs::parse_stat(&text)
            && stat.ppid != pid
        {
            children.entry(stat.ppid).or_default().push(pid);
        }
    }
    children
}

/// Terminates the process instance identified by `pid` + `create_time`.
pub fn terminate(
    pid: u32,
    create_time: ProcessBirthMs,
    allow_critical: bool,
) -> Result<(), ActionError> {
    linux_refuse_system_or_self(pid)?;
    let target = Target::open(pid, create_time)?;
    permit_termination(linux_criticality(pid), allow_critical)?;
    target.signal(libc::SIGKILL)
}

/// Ends the given instances and waits up to `wait` for them to be gone;
/// returns how many were ended.
pub fn end_and_wait(targets: &[(u32, ProcessBirthMs)], wait: Duration) -> usize {
    let mut pending: Vec<(u32, ProcessBirthMs)> = targets
        .iter()
        .copied()
        .filter(|&(pid, create_time)| terminate(pid, create_time, false).is_ok())
        .collect();
    let ended = pending.len();
    let deadline = Instant::now() + wait;
    while !pending.is_empty() && Instant::now() < deadline {
        pending.retain(|&(pid, create_time)| process_birth_ms(pid) == Ok(create_time));
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    ended
}

/// Sets the priority class of a process instance and returns the
/// class it ended up with, read back through `getpriority`.
pub fn set_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: Priority,
) -> Result<Priority, ActionError> {
    let target = Target::open(pid, create_time)?;
    let nice = priority.nice();
    target.change_tasks(
        "process action setpriority",
        &PrivilegedChange::Nice(nice),
        |tid| unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as _, nice) == 0 },
    )?;
    Ok(linux_get_nice(pid)
        .map(Priority::from_nice)
        .unwrap_or(priority))
}

const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const IOPRIO_CLASS_SHIFT: libc::c_int = 13;
const IOPRIO_CLASS_RT: libc::c_int = 1;
const IOPRIO_CLASS_BE: libc::c_int = 2;
const IOPRIO_CLASS_IDLE: libc::c_int = 3;

/// The `ioprio` value of a priority a user may set: the idle class, the last
/// best-effort level, or none of its own (it then follows the nice value).
fn ioprio(priority: IoPriority) -> Option<libc::c_int> {
    match priority {
        IoPriority::VeryLow => Some(IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT),
        IoPriority::Low => Some((IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 7),
        IoPriority::Normal => Some(0),
        IoPriority::High | IoPriority::Critical => None,
    }
}

fn from_ioprio(value: libc::c_int) -> IoPriority {
    let level = value & ((1 << IOPRIO_CLASS_SHIFT) - 1);
    match value >> IOPRIO_CLASS_SHIFT {
        IOPRIO_CLASS_RT => IoPriority::Critical,
        IOPRIO_CLASS_IDLE => IoPriority::VeryLow,
        IOPRIO_CLASS_BE if level > 4 => IoPriority::Low,
        IOPRIO_CLASS_BE if level < 4 => IoPriority::High,
        _ => IoPriority::Normal,
    }
}

/// The I/O priority of a process, as its main thread has it. Without one of
/// its own the kernel answers with the level its nice value gives.
pub(crate) fn io_priority(pid: u32) -> Option<IoPriority> {
    let value = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, pid) };
    (value >= 0).then(|| from_ioprio(value as libc::c_int))
}

/// Sets the I/O priority of a process instance and returns the one it has
/// afterwards. Whether it has any effect is up to the disk's I/O scheduler
/// (BFQ and mq-deadline honour it).
pub fn set_io_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: IoPriority,
) -> Result<IoPriority, ActionError> {
    let value = ioprio(priority).ok_or(ActionError::Refused)?;
    let target = Target::open(pid, create_time)?;
    target.change_tasks(
        "process action ioprio",
        &PrivilegedChange::IoPriority(value),
        |tid| unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid, value) == 0 },
    )?;
    Ok(io_priority(pid).unwrap_or(priority))
}

/// Room for 8192 processors, the most a kernel is built for.
type CpuMask = [u64; 128];

fn affinity_mask(tid: libc::pid_t) -> Option<CpuMask> {
    let mut mask: CpuMask = [0; 128];
    let read =
        unsafe { libc::sched_getaffinity(tid, size_of::<CpuMask>(), mask.as_mut_ptr().cast()) };
    (read == 0).then_some(mask)
}

/// The processors that are online.
fn online() -> Processors {
    let text = std::fs::read_to_string("/sys/devices/system/cpu/online").unwrap_or_default();
    cpu_list(&text).into_iter().map(processor_place).collect()
}

fn limits_of(mask: &CpuMask, online: &Processors) -> CoreLimits {
    let allowed: Processors = mask.to_vec().into();
    CoreLimits {
        sets: Processors::default(),
        affinity: if online.is_subset(&allowed) {
            Processors::default()
        } else {
            allowed
        },
    }
}

/// What each process is kept to, against the processors there are now.
pub(crate) struct CoreReader(Processors);

impl CoreReader {
    pub(crate) fn new() -> Self {
        Self(online())
    }

    pub(crate) fn limits(&self, pid: u32) -> Option<CoreLimits> {
        Some(limits_of(&affinity_mask(pid as libc::pid_t)?, &self.0))
    }
}

/// Keeps a process instance to processors by its affinity, the only means
/// Linux has without cgroups, and returns what it is then kept to.
pub fn set_cores(
    pid: u32,
    create_time: ProcessBirthMs,
    change: &CoreChange,
) -> Result<CoreLimits, ActionError> {
    let wanted = change.affinity.as_ref().ok_or(ActionError::Refused)?;
    if change.sets.as_ref().is_some_and(|sets| !sets.is_empty()) {
        return Err(ActionError::Refused);
    }
    let online = online();
    if !wanted.is_subset(&online) {
        return Err(ActionError::Refused);
    }
    let wanted = if wanted.is_empty() { &online } else { wanted };
    let masks: Vec<u64> = wanted.clone().into();
    let mut mask: CpuMask = [0; 128];
    if masks.len() > mask.len() {
        return Err(ActionError::Refused);
    }
    mask[..masks.len()].copy_from_slice(&masks);
    let target = Target::open(pid, create_time)?;
    target.change_tasks(
        "process action affinity",
        &PrivilegedChange::Cores(masks),
        |tid| unsafe {
            libc::sched_setaffinity(tid, size_of::<CpuMask>(), mask.as_ptr().cast()) == 0
        },
    )?;
    affinity_mask(pid as libc::pid_t)
        .map(|mask| limits_of(&mask, &online))
        .ok_or(ActionError::NotFound)
}

/// There is no Linux equivalent of the Windows memory priority
/// (page residency trimming hint). Structured unsupported error,
/// never a faked success.
pub fn set_memory_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: MemoryPriority,
) -> Result<MemoryPriority, ActionError> {
    let _ = (pid, create_time, priority);
    Err(ActionError::UnsupportedPlatform)
}

/// Linux has no EcoQoS/power-throttling equivalent to
/// switch a process into. Return the structured unsupported error;
/// never simulate the efficiency mode the Windows path applies.
pub fn set_efficiency_mode(
    pid: u32,
    create_time: ProcessBirthMs,
    on: bool,
) -> Result<(), ActionError> {
    let _ = (pid, create_time, on);
    Err(ActionError::UnsupportedPlatform)
}

fn linux_require_suspendable(pid: u32) -> Result<(), ActionError> {
    if linux_criticality(pid)? {
        return Err(ActionError::Critical);
    }
    Ok(())
}

/// Suspends or resumes a process instance with `SIGSTOP`/`SIGCONT`.
/// Signals stop the whole process, so one resume undoes any number of
/// suspensions.
pub fn set_suspended(
    pid: u32,
    create_time: ProcessBirthMs,
    suspend: bool,
) -> Result<(), ActionError> {
    linux_refuse_system_or_self(pid)?;
    if !matches!(create_time.birth(), BirthTime::Verified(_)) {
        return Err(ActionError::NotFound);
    }
    let target = Target::open(pid, create_time)?;
    if suspend {
        linux_require_suspendable(pid)?;
        target.signal(libc::SIGSTOP)
    } else {
        target.signal(libc::SIGCONT)
    }
}

/// Terminates a process and all of its descendants, deepest first.
/// Descendants come from one `/proc` ppid pass; every target retains
/// its birth time and is verified again by `terminate_one`.
pub fn terminate_tree_with<E: From<ActionError>>(
    pid: u32,
    create_time: ProcessBirthMs,
    mut terminate_one: impl FnMut(u32, ProcessBirthMs) -> Result<(), E>,
    classify_error: impl Fn(&E) -> (bool, bool),
) -> Result<TreeKillReport, E> {
    if create_time.is_pending() {
        return Err(ActionError::NotFound.into());
    }
    match process_birth_ms(pid) {
        Ok(actual) if actual == create_time => {}
        _ => return Err(ActionError::NotFound.into()),
    }
    let children = linux_children_map();

    fn collect(
        pid: u32,
        birth: ProcessBirthMs,
        children: &std::collections::HashMap<u32, Vec<u32>>,
        visited: &mut HashSet<u32>,
        deepest_first: &mut Vec<(u32, ProcessBirthMs)>,
    ) {
        if let Some(kids) = children.get(&pid) {
            for &child in kids {
                if child == pid || !visited.insert(child) {
                    continue;
                }
                let Ok(child_birth) = process_birth_ms(child) else {
                    continue;
                };
                // A child must start after its parent; otherwise the
                // parent pid was reused (the Windows lineage rule).
                if birth.is_known() && child_birth.is_known() && birth <= child_birth {
                    collect(child, child_birth, children, visited, deepest_first);
                    deepest_first.push((child, child_birth));
                }
            }
        }
    }

    let mut visited = HashSet::from([pid]);
    let mut deepest_first = Vec::new();
    collect(
        pid,
        create_time,
        &children,
        &mut visited,
        &mut deepest_first,
    );

    let mut report = TreeKillReport::default();
    for (p, c) in deepest_first {
        match terminate_one(p, c) {
            Ok(()) => report.note_outcome(true, false, false),
            Err(err) => {
                let (criticality_unknown, service_outdated) = classify_error(&err);
                report.note_outcome(false, criticality_unknown, service_outdated);
            }
        }
    }
    terminate_one(pid, create_time)?;
    report.terminated += 1;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command, Stdio};

    use super::*;

    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn child() -> (KillOnDrop, u32, ProcessBirthMs) {
        let child = Command::new("sleep")
            .arg("60")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        (KillOnDrop(child), pid, process_birth_ms(pid).unwrap())
    }

    #[test]
    fn an_instance_of_another_birth_is_never_touched() {
        let (_child, pid, birth) = child();
        let other = ProcessBirthMs::from_raw(birth.raw() - 5000);
        assert_eq!(terminate(pid, other, true), Err(ActionError::NotFound));
        assert_eq!(set_suspended(pid, other, true), Err(ActionError::NotFound));
        assert_eq!(
            set_priority(pid, other, Priority::Idle),
            Err(ActionError::NotFound)
        );
        assert_eq!(process_birth_ms(pid), Ok(birth));
    }

    #[test]
    fn priorities_are_set_and_read_back() {
        let (_child, pid, birth) = child();
        let below = Priority::BelowNormal;
        assert_eq!(set_priority(pid, birth, below), Ok(below));
        for priority in [IoPriority::VeryLow, IoPriority::Low] {
            assert_eq!(set_io_priority(pid, birth, priority), Ok(priority));
        }
        assert_eq!(
            set_io_priority(pid, birth, IoPriority::High),
            Err(ActionError::Refused)
        );
    }

    #[test]
    fn cores_are_set_and_lifted() {
        let (_child, pid, birth) = child();
        let limits = CoreReader::new().limits(pid).unwrap();
        let online = online();
        // A test runner confined to some processors has nothing to lift.
        if !limits.is_free() || online.len() < 2 {
            return;
        }
        let first: Processors = online.iter().take(1).collect();
        let change = |affinity| CoreChange {
            sets: None,
            affinity: Some(affinity),
        };
        let now = set_cores(pid, birth, &change(first.clone())).unwrap();
        assert_eq!(now.affinity, first);
        let lifted = set_cores(pid, birth, &change(Processors::default()));
        assert!(lifted.unwrap().is_free());
        let beyond = Processors::of_group(100, 1);
        assert_eq!(
            set_cores(pid, birth, &change(beyond)),
            Err(ActionError::Refused)
        );
    }

    #[test]
    fn suspending_and_ending_act_on_the_instance() {
        let (mut child, pid, birth) = child();
        set_suspended(pid, birth, true).unwrap();
        let state = || {
            let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            crate::procfs::parse_stat(&text).unwrap().state
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while state() != b'T' && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(state(), b'T');
        set_suspended(pid, birth, false).unwrap();
        terminate(pid, birth, false).unwrap();
        child.0.wait().unwrap();
        assert_eq!(terminate(pid, birth, false), Err(ActionError::NotFound));
    }

    #[test]
    fn system_processes_and_argus_itself_are_refused() {
        for pid in [0, 1, std::process::id()] {
            assert_eq!(
                terminate(pid, ProcessBirthMs::from_raw(1), true),
                Err(ActionError::Refused)
            );
        }
        for name in ["systemd", "argus-helperd"] {
            assert!(essential_image(name));
        }
        assert!(!essential_image("argus"));
    }

    #[test]
    fn io_priorities_translate_both_ways() {
        for priority in [IoPriority::VeryLow, IoPriority::Low, IoPriority::Normal] {
            assert_eq!(from_ioprio(ioprio(priority).unwrap()), priority);
        }
        // Best effort 4 is what the kernel gives a process without its own.
        let best_effort = IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT;
        assert_eq!(from_ioprio(best_effort | 4), IoPriority::Normal);
    }
}
