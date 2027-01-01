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

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::IpAddr;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use argus_core::actions::{ActionError, PrivilegedChange};
use argus_core::handles::HelperHolders;
use argus_core::hardware::{EnergyReading, EnergyZone};
use argus_core::inspector::{Descriptors, HelperInspection};
use argus_helper_linux::{
    BINARY_NAME, INSTALL_BIN, MAX_FILES, PROTOCOL_VERSION, SOCKET_PATH, UNIT_NAME,
};
use serde_json::{Value, json};

use crate::service_state::{RepairAction, ServiceIssue, ServiceState, ServiceStatus};

/// How long one request may take before the connection is dropped.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The pause after a failed connection before the next try.
const RETRY: Duration = Duration::from_secs(5);

struct Link {
    stream: Option<BufReader<UnixStream>>,
    failed_at: Option<Instant>,
}

impl Link {
    const fn new() -> Mutex<Self> {
        Mutex::new(Self {
            stream: None,
            failed_at: None,
        })
    }
}

static LINK: Mutex<Link> = Link::new();
/// Searching through open files takes the helper a while; the sampler does not
/// wait for it.
static SEARCHES: Mutex<Link> = Link::new();

fn connect() -> std::io::Result<BufReader<UnixStream>> {
    let stream = UnixStream::connect(SOCKET_PATH)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(BufReader::new(stream))
}

/// One request and its reply; none when the helper is absent or fails.
fn request(message: &Value) -> Option<Value> {
    request_over(&LINK, message)
}

fn request_over(link: &Mutex<Link>, message: &Value) -> Option<Value> {
    let mut link = link.lock().unwrap_or_else(|e| e.into_inner());
    if link.stream.is_none() {
        if link.failed_at.is_some_and(|at| at.elapsed() < RETRY)
            || !std::path::Path::new(SOCKET_PATH).exists()
        {
            return None;
        }
        match connect() {
            Ok(stream) => link.stream = Some(stream),
            Err(error) => {
                log::debug!("privileged helper: cannot connect: {error}");
                link.failed_at = Some(Instant::now());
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
    parsed
}

/// Forgets a failed connection, so the next request tries at once.
fn reset() {
    for link in [&LINK, &SEARCHES] {
        let mut link = link.lock().unwrap_or_else(|e| e.into_inner());
        link.stream = None;
        link.failed_at = None;
    }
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

fn process_hook(pids: &[u32]) -> Vec<argus_core::collector::HelperProcess> {
    let Some(reply) = request(&json!({ "op": "proc", "pids": pids })) else {
        return Vec::new();
    };
    let Some(rows) = reply.get("rows").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
            Some(argus_core::collector::HelperProcess {
                pid: u32::try_from(row.get("pid")?.as_u64()?).ok()?,
                path: text("exe"),
                io: text("io"),
            })
        })
        .collect()
}

/// The request for a change to the process that started at `start`, which the
/// helper checks so a reused pid is never touched.
fn change_request(pid: u32, start: u64, change: &PrivilegedChange) -> Value {
    match change {
        PrivilegedChange::Signal(signal) => {
            json!({ "op": "signal", "pid": pid, "start": start, "signal": signal })
        }
        PrivilegedChange::Nice(nice) => {
            json!({ "op": "nice", "pid": pid, "start": start, "nice": nice })
        }
        PrivilegedChange::IoPriority(value) => {
            json!({ "op": "ioPriority", "pid": pid, "start": start, "value": value })
        }
        PrivilegedChange::Cores(words) => {
            json!({ "op": "cores", "pid": pid, "start": start, "words": words })
        }
    }
}

fn change_hook(pid: u32, start: u64, change: &PrivilegedChange) -> bool {
    let done = succeeded(request(&change_request(pid, start, change)));
    log::info!("privileged helper: {change:?} for pid {pid}: done={done}");
    done
}

fn holders(reply: Value) -> Option<HelperHolders> {
    #[derive(serde::Deserialize)]
    struct Row {
        pid: u32,
        path: String,
        count: usize,
    }
    #[derive(serde::Deserialize)]
    struct Reply {
        rows: Vec<Row>,
        checked: usize,
        denied: usize,
        truncated: bool,
    }
    let reply: Reply = serde_json::from_value(reply).ok()?;
    Some(HelperHolders {
        rows: reply
            .rows
            .into_iter()
            .map(|row| (row.pid, row.path, row.count))
            .collect(),
        checked: reply.checked,
        denied: reply.denied,
        truncated: reply.truncated,
    })
}

fn holders_hook(pids: &[u32], paths: &[String]) -> Option<HelperHolders> {
    let message = json!({ "op": "holders", "pids": pids, "paths": paths });
    holders(request_over(&SEARCHES, &message)?)
}

/// The list under `key`, and an empty one from a helper that does not know
/// the request.
fn listed<T: serde::de::DeserializeOwned>(reply: Option<Value>, key: &str) -> Vec<T> {
    reply
        .and_then(|mut reply| serde_json::from_value(reply.get_mut(key)?.take()).ok())
        .unwrap_or_default()
}

fn graphics_hook(pids: &[u32]) -> Vec<(u32, u32)> {
    let mut files = listed(
        request_over(&SEARCHES, &json!({ "op": "graphics", "pids": pids })),
        "files",
    );
    files.truncate(MAX_FILES);
    files
}

fn graphics_usage_hook(files: &[(u32, u32)]) -> Vec<(u32, String)> {
    listed(
        request(&json!({ "op": "graphicsUsage", "files": files })),
        "rows",
    )
}

fn sockets_hook(inodes: &[u64]) -> HashMap<u64, u32> {
    let reply = request_over(&SEARCHES, &json!({ "op": "sockets", "inodes": inodes }));
    listed::<(u64, u32)>(reply, "owners").into_iter().collect()
}

fn close_reply(reply: Option<Value>) -> Result<(), ActionError> {
    // Absent, or too old to know the request.
    let reply = reply.ok_or(ActionError::AccessDenied)?;
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    match reply.get("error").and_then(Value::as_str) {
        Some("stale") => Err(ActionError::NotFound),
        Some(_) => Err(ActionError::AccessDenied),
        None => Err(ActionError::Failed),
    }
}

fn close_tcp_hook(local: (IpAddr, u16), remote: (IpAddr, u16)) -> Result<(), ActionError> {
    let message = json!({
        "op": "closeConnection",
        "local": local.0,
        "localPort": local.1,
        "remote": remote.0,
        "remotePort": remote.1,
    });
    let result = close_reply(request_over(&SEARCHES, &message));
    log::info!("privileged helper: close a connection: {result:?}");
    result
}

fn inspect_request(pid: u32, start: u64, what: &str) -> Option<Value> {
    let message = json!({ "op": "inspect", "pid": pid, "start": start, "what": what });
    request_over(&SEARCHES, &message)
}

fn descriptors_hook(pid: u32, start: u64) -> Option<Descriptors> {
    let mut reply = inspect_request(pid, start, "descriptors")?;
    let files = serde_json::from_value(reply.get_mut("files")?.take()).ok()?;
    Some((files, reply.get("truncated")?.as_bool()?))
}

fn maps_hook(pid: u32, start: u64) -> Option<String> {
    let reply = inspect_request(pid, start, "modules")?;
    Some(reply.get("maps")?.as_str()?.to_owned())
}

fn energy(reply: &Value) -> Option<EnergyReading> {
    let zones = reply.get("zones")?.as_array()?.iter().map(|zone| {
        let text = |key: &str| Some(zone.get(key)?.as_str()?.to_owned());
        let number = |key: &str| zone.get(key)?.as_u64();
        Some(EnergyZone {
            zone: text("zone")?,
            name: text("name")?,
            millijoules: number("millijoules")?,
            range: number("range")?,
        })
    });
    Some(EnergyReading {
        micros: reply.get("micros")?.as_u64()?,
        zones: zones.collect::<Option<Vec<_>>>()?,
    })
}

fn energy_hook() -> Option<EnergyReading> {
    energy(&request(&json!({ "op": "energy" }))?)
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
    argus_core::actions::set_privileged_change_fn(change_hook);
    argus_core::handles::set_helper_holders_fn(holders_hook);
    argus_core::hardware::set_helper_graphics(argus_core::hardware::HelperGraphics {
        files: graphics_hook,
        usage: graphics_usage_hook,
    });
    argus_core::hardware::set_dmi_table_fn(dmi_hook);
    argus_core::hardware::set_energy_fn(energy_hook);
    argus_core::socket_owners::set_socket_owners_fn(sockets_hook);
    argus_core::connections::set_close_tcp_fn(close_tcp_hook);
    argus_core::inspector::set_helper_inspection(HelperInspection {
        descriptors: descriptors_hook,
        maps: maps_hook,
    });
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

/// The helper's program where root can start it. An AppImage is mounted for
/// this account alone, not even for root: from there it is a copy that lasts
/// as long as this value.
struct Program {
    path: PathBuf,
    copy: Option<PathBuf>,
}

impl Program {
    fn bundled() -> Result<Self, ServiceIssue> {
        let path = bundled_binary().ok_or_else(|| {
            issue(argus_core::tr!(
                "service.linux.helperMissing",
                name = BINARY_NAME
            ))
        })?;
        if !crate::program_linux::is_appimage() {
            return Ok(Self { path, copy: None });
        }
        Self::copied(&path).map_err(|error| {
            log::warn!("privileged helper: cannot copy the program: {error}");
            issue(argus_core::tr!("service.linux.failed", code = "copy"))
        })
    }

    fn copied(from: &std::path::Path) -> std::io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")))
            .ok_or(std::io::ErrorKind::NotFound)?;
        std::fs::create_dir_all(&cache)?;
        let folder = cache.join(format!("argus-helper-{}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&folder)?;
        let program = Self {
            path: folder.join(BINARY_NAME),
            copy: Some(folder),
        };
        std::fs::copy(from, &program.path)?;
        std::fs::set_permissions(&program.path, std::fs::Permissions::from_mode(0o700))?;
        Ok(program)
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some(folder) = &self.copy {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_dir(folder);
        }
    }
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

pub fn manage(
    action: crate::service_state::ManageServiceAction,
) -> Result<ServiceStatus, ServiceIssue> {
    use crate::service_state::ManageServiceAction as Action;
    match action {
        Action::Install | Action::Update | Action::Repair => {
            let program = Program::bundled()?;
            pkexec(&program.path.to_string_lossy(), &["install"])?;
        }
        Action::Start => pkexec("systemctl", &["start", UNIT_NAME])?,
        Action::Uninstall => {
            let installed = std::path::Path::new(INSTALL_BIN);
            let program = if installed.is_file() {
                Program {
                    path: installed.to_path_buf(),
                    copy: None,
                }
            } else {
                Program::bundled()?
            };
            pkexec(&program.path.to_string_lossy(), &["uninstall"])?;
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

#[cfg(test)]
mod tests {
    use super::{Program, change_request, close_reply, energy, holders, listed};
    use argus_core::actions::{ActionError, PrivilegedChange};
    use serde_json::json;

    #[test]
    fn a_change_names_the_instance_and_what_to_set() {
        let request = change_request(7, 90, &PrivilegedChange::Cores(vec![5, 1]));
        let expected = json!({"op":"cores","pid":7,"start":90,"words":[5,1]});
        assert_eq!(request, expected);
        let request = change_request(7, 90, &PrivilegedChange::IoPriority(3 << 13));
        assert_eq!(request["value"], 24576);
    }

    #[test]
    fn a_helper_that_does_not_know_a_request_has_found_nothing() {
        let unknown = json!({"ok":false,"error":"invalid"});
        assert!(holders(unknown.clone()).is_none());
        assert!(listed::<(u32, u32)>(Some(unknown), "files").is_empty());
        let rows = json!({"ok":true,"rows":[{"pid":4,"path":"/a","count":2}],
            "checked":9,"denied":1,"truncated":false});
        let found = holders(rows).unwrap();
        assert_eq!(found.rows, [(4, "/a".to_owned(), 2)]);
        assert_eq!((found.checked, found.denied), (9, 1));
    }

    #[test]
    fn a_connection_that_stays_open_says_why() {
        let told = |reply| close_reply(Some(reply));
        assert!(told(json!({"ok":true})).is_ok());
        let gone = told(json!({"ok":false,"error":"stale"}));
        assert!(matches!(gone, Err(ActionError::NotFound)));
        let unknown = told(json!({"ok":false,"error":"invalid"}));
        assert!(matches!(unknown, Err(ActionError::AccessDenied)));
        assert!(matches!(close_reply(None), Err(ActionError::AccessDenied)));
        let failed = told(json!({"ok":false,"errno":95}));
        assert!(matches!(failed, Err(ActionError::Failed)));
    }

    #[test]
    fn an_energy_reply_is_read_whole_or_not_at_all() {
        let zone = json!({"zone":"intel-rapl:0","name":"package-0","millijoules":7,"range":9});
        let reading = energy(&json!({"ok":true,"micros":5,"zones":[zone]})).unwrap();
        assert_eq!((reading.micros, reading.zones[0].millijoules), (5, 7));
        assert!(energy(&json!({"ok":true,"micros":5,"zones":[{"zone":"x"}]})).is_none());
        // What a helper of the first protocol answers.
        assert!(energy(&json!({"ok":false,"error":"invalid"})).is_none());
    }

    #[test]
    fn the_copy_for_root_goes_away_with_its_use() {
        let source = std::env::current_exe().unwrap();
        let program = Program::copied(&source).unwrap();
        let folder = program.copy.clone().unwrap();
        assert_eq!(
            std::fs::metadata(&program.path).unwrap().len(),
            std::fs::metadata(&source).unwrap().len()
        );
        drop(program);
        assert!(!folder.exists());
    }
}
