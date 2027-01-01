//! The process and system clocks of `/proc` that several readers share. It
//! depends on none of them.

/// `USER_HZ` from `sysconf(_SC_CLK_TCK)`, cached; 100 is the x86_64
/// default when the call fails.
pub(crate) fn clock_hz() -> u64 {
    use std::sync::OnceLock;
    static HZ: OnceLock<u64> = OnceLock::new();
    *HZ.get_or_init(|| {
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz > 0 { hz as u64 } else { 100 }
    })
}

/// The account's name, asked for once: names do not change under a running
/// program.
pub(crate) fn account_name(uid: u32) -> Option<std::sync::Arc<str>> {
    static NAMES: std::sync::Mutex<
        Option<std::collections::HashMap<u32, Option<std::sync::Arc<str>>>>,
    > = std::sync::Mutex::new(None);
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
                (!name.is_empty()).then(|| std::sync::Arc::from(name.as_ref()))
            }
        })
        .clone()
}

/// Boot time (Unix seconds) from the `btime` line of `/proc/stat`.
pub(crate) fn boot_time_secs() -> u64 {
    std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix("btime ")
                    .and_then(|rest| rest.trim().parse::<u64>().ok())
            })
        })
        .unwrap_or(0)
}

/// One process's `starttime` ticks (field 22 of `/proc/<pid>/stat`).
pub(crate) fn start_ticks_of(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat(&text).map(|stat| stat.starttime)
}

/// Birth time (Unix ms) of the instance currently carrying `pid`:
/// `btime` plus the start ticks converted at `USER_HZ`. Shared by the
/// actions and handle-scan Linux sections.
pub(crate) fn birth_ms_of(pid: u32) -> Option<i64> {
    birth_ms_from_boot(start_ticks_of(pid)?)
}

/// Birth time (Unix ms) of a process that started at these ticks.
pub(crate) fn birth_ms_from_boot(starttime: u64) -> Option<i64> {
    let btime = boot_time_secs();
    if btime == 0 {
        return None;
    }
    birth_ms(btime, starttime)
}

pub(crate) fn birth_ms(btime_secs: u64, starttime_ticks: u64) -> Option<i64> {
    let ms = (btime_secs as i128)
        .checked_mul(1000)?
        .checked_add((starttime_ticks as i128 * 1000) / clock_hz() as i128)?;
    i64::try_from(ms).ok()
}

/// The fields of `/proc/<pid>/stat` this crate reads. `comm` may hold
/// spaces and parentheses, so the fields after it are taken from the
/// last `)` onward.
pub(crate) struct Stat {
    pub comm: String,
    pub state: u8,
    pub ppid: u32,
    pub utime: u64,
    pub stime: u64,
    pub priority: i32,
    pub num_threads: u32,
    pub starttime: u64,
    pub minflt: u64,
    pub majflt: u64,
}

pub(crate) fn parse_stat(text: &str) -> Option<Stat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close < open {
        return None;
    }
    let comm = text[open + 1..close].to_owned();
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // rest[0] is field 3 (state); field N sits at rest[N - 3].
    let num = |field: usize| rest.get(field - 3).and_then(|tok| tok.parse::<u64>().ok());
    let state = rest
        .first()
        .and_then(|tok| tok.as_bytes().first())
        .copied()?;
    Some(Stat {
        comm,
        state,
        ppid: num(4)? as u32,
        utime: num(14)?,
        stime: num(15)?,
        priority: rest.get(18 - 3).and_then(|tok| tok.parse::<i64>().ok())? as i32,
        num_threads: num(20)? as u32,
        starttime: num(22)?,
        minflt: num(10).unwrap_or(0),
        majflt: num(12).unwrap_or(0),
    })
}
