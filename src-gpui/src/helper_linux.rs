//! The Linux privileged helper (`argus-helperd`, crate `argus-helper-linux`):
//! its systemd state for the settings card, the pkexec setup the card's
//! buttons run, and the socket client the sampler and the process actions
//! use.
//!
//! The helper hooks are installed at start whatever the state, and each one
//! answers nothing while the helper is absent, so a helper installed while
//! Argus runs is used from its next sample on. A missing socket is checked
//! before connecting, and a failed connection waits a few seconds before
//! the next try, so an absent helper costs the sampler no more than a
//! `stat`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use argus_helper_linux::{BINARY_NAME, INSTALL_BIN, PROTOCOL_VERSION, SOCKET_PATH, UNIT_NAME};
use serde_json::{Value, json};

use crate::service::{RepairAction, ServiceIssue, ServiceState, ServiceStatus};

/// How long one request may take before the connection is dropped.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The pause after a failed connection before the next try.
const RETRY: Duration = Duration::from_secs(5);

struct Link {
    stream: Option<BufReader<UnixStream>>,
    failed_at: Option<Instant>,
}

static LINK: Mutex<Link> = Mutex::new(Link {
    stream: None,
    failed_at: None,
});
static CONNECTED: AtomicBool = AtomicBool::new(false);

fn connect() -> std::io::Result<BufReader<UnixStream>> {
    let stream = UnixStream::connect(SOCKET_PATH)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(BufReader::new(stream))
}

/// One request and its reply; none when the helper is absent or fails.
fn request(message: &Value) -> Option<Value> {
    let mut link = LINK.lock().unwrap_or_else(|e| e.into_inner());
    if link.stream.is_none() {
        if link.failed_at.is_some_and(|at| at.elapsed() < RETRY)
            || !std::path::Path::new(SOCKET_PATH).exists()
        {
            CONNECTED.store(false, Ordering::Relaxed);
            return None;
        }
        match connect() {
            Ok(stream) => link.stream = Some(stream),
            Err(error) => {
                log::debug!("privileged helper: cannot connect: {error}");
                link.failed_at = Some(Instant::now());
                CONNECTED.store(false, Ordering::Relaxed);
                return None;
            }
        }
    }
    let stream = link.stream.as_mut()?;
    let mut text = message.to_string();
    text.push('\n');
    let mut reply = String::new();
    let answered = stream.get_mut().write_all(text.as_bytes()).is_ok()
        && stream.read_line(&mut reply).is_ok_and(|read| read > 0);
    let parsed = answered
        .then(|| serde_json::from_str::<Value>(&reply).ok())
        .flatten();
    if parsed.is_none() {
        link.stream = None;
        link.failed_at = Some(Instant::now());
    }
    CONNECTED.store(parsed.is_some(), Ordering::Relaxed);
    parsed
}

/// Forgets a failed connection, so the next request tries at once.
fn reset() {
    let mut link = LINK.lock().unwrap_or_else(|e| e.into_inner());
    link.stream = None;
    link.failed_at = None;
}

/// The helper's protocol version and build, when it answers.
fn ping() -> Option<(u64, String)> {
    let reply = request(&json!({ "op": "ping" }))?;
    let version = reply.get("version")?.as_u64()?;
    let build = reply
        .get("build")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some((version, build.to_owned()))
}

fn succeeded(reply: Option<Value>) -> bool {
    reply.is_some_and(|reply| reply.get("ok").and_then(Value::as_bool) == Some(true))
}

/// The start time in clock ticks (`/proc/<pid>/stat` field 22), which the
/// helper checks so a reused pid is never touched.
fn start_ticks(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &text[text.rfind(')')? + 1..];
    rest.split_whitespace().nth(22 - 3)?.parse().ok()
}

fn process_hook(pids: &[u32]) -> Vec<argus_core::collector::HelperProcessRow> {
    let Some(reply) = request(&json!({ "op": "proc", "pids": pids })) else {
        return Vec::new();
    };
    let Some(rows) = reply.get("rows").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let pid = u32::try_from(row.get("pid")?.as_u64()?).ok()?;
            let exe = row.get("exe").and_then(Value::as_str).map(str::to_owned);
            let read = row.get("read").and_then(Value::as_u64);
            let write = row.get("write").and_then(Value::as_u64);
            Some((pid, exe, read, write))
        })
        .collect()
}

fn signal_hook(pid: u32, signal: i32) -> bool {
    let Some(start) = start_ticks(pid) else {
        return false;
    };
    let done = succeeded(request(
        &json!({ "op": "signal", "pid": pid, "start": start, "signal": signal }),
    ));
    log::info!("privileged helper: signal {signal} to pid {pid}: done={done}");
    done
}

fn setpriority_hook(pid: u32, nice: i64) -> bool {
    let Some(start) = start_ticks(pid) else {
        return false;
    };
    let done = succeeded(request(
        &json!({ "op": "nice", "pid": pid, "start": start, "nice": nice }),
    ));
    log::info!("privileged helper: nice {nice} for pid {pid}: done={done}");
    done
}

fn dmi_hook() -> Option<Vec<u8>> {
    let reply = request(&json!({ "op": "dmi" }))?;
    let hex = reply.get("hex")?.as_str()?;
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect()
}

/// Installs the helper hooks and reports whether the helper answers now.
pub fn startup() -> bool {
    argus_core::collector::set_helper_process_fn(process_hook);
    argus_core::actions::set_privilege_signal_hook(signal_hook);
    argus_core::actions::set_privilege_setpriority_hook(setpriority_hook);
    argus_core::hardware::set_dmi_table_fn(dmi_hook);
    match ping() {
        Some((version, build)) => {
            log::info!("privileged helper: connected; protocol={version}; build={build}");
            true
        }
        None => {
            log::info!("privileged helper: not connected");
            false
        }
    }
}

// -- service state and setup ------------------------------------------------

/// systemd's view of the unit: `LoadState` and `ActiveState`.
fn unit_state() -> Option<(String, String)> {
    let output = std::process::Command::new("systemctl")
        .args(["show", UNIT_NAME, "--property=LoadState,ActiveState"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(str::to_owned)
    };
    Some((field("LoadState")?, field("ActiveState")?))
}

pub fn status() -> ServiceStatus {
    let Some((load, active)) = unit_state() else {
        return ServiceStatus {
            state: ServiceState::Unavailable,
            ..Default::default()
        };
    };
    if load == "not-found" {
        return ServiceStatus::default();
    }
    let state = match active.as_str() {
        "active" | "reloading" => ServiceState::Running,
        "activating" => ServiceState::StartPending,
        "deactivating" => ServiceState::StopPending,
        "failed" => ServiceState::Broken,
        _ => ServiceState::Stopped,
    };
    let answer = if state == ServiceState::Running {
        reset();
        ping()
    } else {
        None
    };
    let incompatible = answer
        .as_ref()
        .is_some_and(|(version, _)| *version != PROTOCOL_VERSION);
    let outdated = answer
        .as_ref()
        .is_some_and(|(_, build)| build != env!("CARGO_PKG_VERSION"));
    ServiceStatus {
        state,
        authorized: answer.is_some(),
        version: answer.map(|(_, build)| build),
        incompatible,
        repair: if state == ServiceState::Broken {
            Some(RepairAction::Repair)
        } else if incompatible || outdated {
            Some(RepairAction::Update)
        } else {
            None
        },
        ..Default::default()
    }
}

/// The helper built with this Argus, next to its executable.
fn bundled_binary() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.parent()?.join(BINARY_NAME);
    path.is_file().then_some(path)
}

fn issue(message: String) -> ServiceIssue {
    ServiceIssue::Text { message }
}

/// Runs `program args` as root through pkexec, which asks for an
/// administrator's password in the desktop's own dialog.
fn pkexec(program: &str, args: &[&str]) -> Result<(), ServiceIssue> {
    log::info!("privileged helper: pkexec {program} {}", args.join(" "));
    let output = std::process::Command::new("pkexec")
        .arg(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| {
            log::warn!("privileged helper: pkexec failed to start: {error}");
            issue(argus_core::tr!("service.linux.pkexecMissing"))
        })?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => Ok(()),
        // pkexec: 126 when the dialog was dismissed, 127 when not
        // authorized.
        Some(126 | 127) => {
            log::info!(
                "privileged helper: authorization refused: {}",
                stderr.trim()
            );
            Err(issue(argus_core::tr!("service.canceled")))
        }
        code => {
            let code = code.map_or_else(|| "?".to_owned(), |code| code.to_string());
            log::warn!("privileged helper: setup exited {code}: {}", stderr.trim());
            Err(issue(argus_core::tr!("service.linux.failed", code = code)))
        }
    }
}

pub fn manage(action: crate::service::ManageServiceAction) -> Result<ServiceStatus, ServiceIssue> {
    use crate::service::ManageServiceAction as Action;
    match action {
        Action::Install | Action::Update | Action::Repair => {
            let binary = bundled_binary().ok_or_else(|| {
                issue(argus_core::tr!(
                    "service.linux.helperMissing",
                    name = BINARY_NAME
                ))
            })?;
            pkexec(&binary.to_string_lossy(), &["install"])?;
        }
        Action::Start => pkexec("systemctl", &["start", UNIT_NAME])?,
        Action::Uninstall => {
            let installed = std::path::Path::new(INSTALL_BIN);
            let binary = if installed.is_file() {
                installed.to_path_buf()
            } else {
                bundled_binary().ok_or_else(|| {
                    issue(argus_core::tr!(
                        "service.linux.helperMissing",
                        name = BINARY_NAME
                    ))
                })?
            };
            pkexec(&binary.to_string_lossy(), &["uninstall"])?;
        }
    }
    // The service starts in the background: wait briefly for it to answer.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = status();
        if action == Action::Uninstall
            || status.authorized
            || status.state == ServiceState::Broken
            || Instant::now() >= deadline
        {
            log::info!(
                "privileged helper: {} done; state={}; connected={}",
                action.as_str(),
                status.state,
                status.authorized
            );
            return Ok(status);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
