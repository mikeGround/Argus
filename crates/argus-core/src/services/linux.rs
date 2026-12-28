//! Services on Linux: the units of systemd, those of the system and those of
//! the account's own instance, through `systemctl`.
//!
//! A unit of the account's own is named `user/<unit>`: both instances can
//! have one of the same name, and no unit's name has a slash.

use std::collections::HashMap;
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{ServiceAction, ServiceInfo, StartType};
use crate::actions::ActionError;

const USER: &str = "user/";
/// How long the units nobody has loaded are kept: only installing a program
/// or a change made here alters them.
const UNLOADED_FOR: Duration = Duration::from_secs(60);
const PROPERTIES: &str = "--property=Id,Description,LoadState,ActiveState,SubState,\
    UnitFileState,MainPID,ExecStart,User,CanStop";

fn systemctl(user: bool, arguments: &[&str]) -> Result<Output, ActionError> {
    let mut command = Command::new("systemctl");
    if user {
        command.arg("--user");
    }
    command
        .args(arguments)
        // What it says is read below, in the language it is matched in.
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => ActionError::UnsupportedPlatform,
            std::io::ErrorKind::PermissionDenied => ActionError::AccessDenied,
            _ => ActionError::Failed,
        })
}

/// Why `systemctl` failed, by what it said.
fn failure(said: &str) -> ActionError {
    let said = said.to_lowercase();
    let any = |parts: &[&str]| parts.iter().any(|part| said.contains(part));
    if any(&["not loaded", "not be found", "not found", "does not exist"]) {
        ActionError::NotFound
    } else if any(&[
        "not permitted",
        "permission",
        "access denied",
        "authentication",
        "authorized",
    ]) {
        ActionError::AccessDenied
    } else {
        ActionError::Failed
    }
}

pub(crate) fn read(user: bool, arguments: &[&str]) -> Result<String, ActionError> {
    let output = systemctl(user, arguments)?;
    // `show` answers for the units it knows and fails for the others.
    if output.status.success() || !output.stdout.is_empty() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let error = failure(&String::from_utf8_lossy(&output.stderr));
    crate::diagnostics::warn(
        if user {
            "service list, account"
        } else {
            "service list"
        },
        format!("exit={}", output.status.code().unwrap_or(-1)),
    );
    Err(error)
}

/// A change. For a unit of the system polkit asks for an administrator, in a
/// dialog of the desktop.
pub(crate) fn change(user: bool, arguments: &[&str]) -> Result<(), ActionError> {
    let output = systemctl(user, arguments)?;
    if output.status.success() {
        return Ok(());
    }
    crate::diagnostics::warn(
        "service change",
        format!("exit={}", output.status.code().unwrap_or(-1)),
    );
    Err(failure(&String::from_utf8_lossy(&output.stderr)))
}

/// Whose unit a name means, and the unit.
fn unit(name: &str) -> Result<(bool, &str), ActionError> {
    let (user, unit) = match name.strip_prefix(USER) {
        Some(unit) => (true, unit),
        None => (false, name),
    };
    // Never an option, a path or a pattern.
    let plain = unit.ends_with(".service")
        && !unit.starts_with('-')
        && !unit.contains(['/', '*', '?', '[', ' ']);
    plain.then_some((user, unit)).ok_or(ActionError::NotFound)
}

fn state(active: &str, sub: &str) -> &'static str {
    match (active, sub) {
        ("activating", _) => "startPending",
        ("deactivating", _) => "stopPending",
        ("active" | "reloading", _) => "running",
        _ => "stopped",
    }
}

fn start_type(unit_file: &str) -> Option<&'static str> {
    match unit_file {
        "enabled" | "enabled-runtime" | "linked" | "generated" => Some("auto"),
        // Something else starts these: another unit, a socket or a timer.
        "disabled" | "static" | "indirect" => Some("manual"),
        "masked" | "masked-runtime" => Some("disabled"),
        _ => None,
    }
}

/// The command line in `{ path=… ; argv[]=… ; ignore_errors=… }`.
pub(crate) fn command_line(exec: &str) -> Option<&str> {
    let line = exec.split_once("argv[]=")?.1;
    let line = line.split_once(" ; ignore_errors=")?.0.trim();
    (!line.is_empty()).then_some(line)
}

/// A unit's name as it was before systemd escaped it: `\x2d` is a dash.
pub(crate) fn unescaped(name: &str) -> String {
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name;
    while let Some((before, after)) = rest.split_once("\\x") {
        bytes.extend(before.bytes());
        match after
            .get(..2)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            Some(byte) => {
                bytes.push(byte);
                rest = &after[2..];
            }
            None => {
                bytes.extend(b"\\x");
                rest = after;
            }
        }
    }
    bytes.extend(rest.bytes());
    String::from_utf8(bytes).unwrap_or_else(|_| name.to_owned())
}

/// One unit of `systemctl show`'s answer, with whether it is loaded.
fn service(block: &str, user: bool, account: &str) -> Option<ServiceInfo> {
    let fields: HashMap<&str, &str> = block
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let get = |key: &str| fields.get(key).copied().unwrap_or_default();
    let id = get("Id");
    let stem = id.strip_suffix(".service")?;
    if get("LoadState") == "not-found" {
        return None;
    }
    let state = state(get("ActiveState"), get("SubState"));
    let description = get("Description");
    Some(ServiceInfo {
        name: if user {
            format!("{USER}{id}")
        } else {
            id.to_owned()
        },
        display_name: unescaped(stem),
        // Without one of its own, systemd repeats the name.
        description: (!description.is_empty() && description != id).then(|| description.into()),
        state,
        start_type: start_type(get("UnitFileState")),
        pid: get("MainPID").parse().unwrap_or(0),
        path: command_line(get("ExecStart")).map(Into::into),
        account: Some(match get("User") {
            "" => account.into(),
            name => name.into(),
        }),
        can_stop: state == "running" && get("CanStop") == "yes",
        ..Default::default()
    })
}

fn show(user: bool, units: &[&str], account: &str) -> Result<Vec<ServiceInfo>, ActionError> {
    let mut arguments = vec!["show", "--no-pager", PROPERTIES, "--"];
    arguments.extend(units);
    Ok(read(user, &arguments)?
        .split("\n\n")
        .filter_map(|block| service(block, user, account))
        .collect())
}

/// The installed units, but templates and second names.
fn installed(user: bool) -> Result<Vec<String>, ActionError> {
    let text = read(
        user,
        &[
            "list-unit-files",
            "--type=service",
            "--no-legend",
            "--plain",
        ],
    )?;
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (unit, kind) = (fields.next()?, fields.next()?);
            (!unit.contains("@.") && kind != "alias").then(|| unit.to_owned())
        })
        .collect())
}

type Unloaded = (Instant, Vec<ServiceInfo>);

#[derive(Default)]
pub struct ServiceCatalog {
    /// The units not loaded, of the system and of the account, and when they
    /// were read.
    unloaded: [Mutex<Option<Unloaded>>; 2],
}

impl ServiceCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate(&self, _name: &str) {
        for unloaded in &self.unloaded {
            *unloaded.lock().unwrap_or_else(|error| error.into_inner()) = None;
        }
    }

    fn of(&self, user: bool, account: &str) -> Result<Vec<ServiceInfo>, ActionError> {
        // A pattern matches the loaded units.
        let mut services = show(user, &["*.service"], account)?;
        let mut unloaded = self.unloaded[usize::from(user)]
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if unloaded
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= UNLOADED_FOR)
        {
            let mut names = installed(user)?;
            names.retain(|unit| {
                !services
                    .iter()
                    .any(|service| service.name.strip_prefix(USER).unwrap_or(&service.name) == unit)
            });
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let read = if names.is_empty() {
                Vec::new()
            } else {
                show(user, &names, account)?
            };
            *unloaded = Some((Instant::now(), read));
        }
        let rest = unloaded.iter().flat_map(|(_, rest)| rest);
        let loaded = services.len();
        for service in rest {
            // Loaded meanwhile.
            if !services[..loaded]
                .iter()
                .any(|known| known.name == service.name)
            {
                services.push(service.clone());
            }
        }
        Ok(services)
    }

    pub fn list(&self) -> Result<Vec<ServiceInfo>, ActionError> {
        let mut services = self.of(false, "root")?;
        // An account without an instance of its own still has the system's.
        let account = std::env::var("USER").unwrap_or_default();
        services.extend(self.of(true, &account).unwrap_or_default());
        services.sort_by_cached_key(|service| service.display_name.to_lowercase());
        Ok(services)
    }

    pub fn control(&self, name: &str, action: ServiceAction) -> Result<(), ActionError> {
        let (user, unit) = unit(name)?;
        let verb = match action {
            ServiceAction::Start => "start",
            ServiceAction::Stop => "stop",
            ServiceAction::Restart => "restart",
        };
        change(user, &[verb, "--", unit])
    }

    pub fn set_start_type(&self, name: &str, start: StartType) -> Result<(), ActionError> {
        let (user, unit) = unit(name)?;
        let current = read(
            user,
            &["show", "--property=UnitFileState", "--value", "--", unit],
        )?;
        let result = (|| {
            let masked = current.trim().starts_with("masked");
            match start {
                StartType::Disabled => return change(user, &["mask", "--", unit]),
                StartType::AutoDelayed => return Err(ActionError::UnsupportedPlatform),
                StartType::Auto | StartType::Manual => {}
            }
            if masked {
                change(user, &["unmask", "--", unit])?;
            }
            if start == StartType::Manual {
                // A masked unit was not enabled.
                return match current.trim() {
                    "enabled" | "enabled-runtime" => change(user, &["disable", "--", unit]),
                    _ => Ok(()),
                };
            }
            // `enable` says nothing is wrong about a unit that does not tell
            // when to start, and changes nothing.
            change(user, &["enable", "--", unit])?;
            let now = read(
                user,
                &["show", "--property=UnitFileState", "--value", "--", unit],
            )?;
            if start_type(now.trim()) == Some("auto") {
                Ok(())
            } else {
                Err(ActionError::Refused)
            }
        })();
        self.invalidate(name);
        result
    }

    pub fn set_start_type_in_registry(
        &self,
        _name: &str,
        _start: StartType,
    ) -> Result<(), ActionError> {
        Err(ActionError::UnsupportedPlatform)
    }

    /// Units belong to the packages that brought them.
    pub fn delete(&self, _name: &str) -> Result<(), ActionError> {
        Err(ActionError::UnsupportedPlatform)
    }
}

/// Whether systemd still knows the unit.
pub fn remains(name: &str) -> bool {
    unit(name).is_ok_and(|(user, unit)| {
        read(
            user,
            &["show", "--property=LoadState", "--value", "--", unit],
        )
        .is_ok_and(|state| state.trim() != "not-found")
    })
}

pub fn sweep_caches() {}

#[cfg(test)]
mod tests {
    use super::*;

    const CUPS: &str = "Id=cups.service\nDescription=CUPS Scheduler\nLoadState=loaded\n\
        ActiveState=active\nSubState=running\nUnitFileState=enabled\nCanStop=yes\n\
        MainPID=1301\nExecStart={ path=/usr/sbin/cupsd ; argv[]=/usr/sbin/cupsd -l ; \
        ignore_errors=no ; start_time=[n/a] ; status=0/0 }\nUser=";

    #[test]
    fn a_unit_is_read_from_its_properties() {
        let cups = service(CUPS, false, "root").unwrap();
        assert_eq!((cups.name.as_str(), cups.pid), ("cups.service", 1301));
        assert_eq!((cups.state, cups.start_type), ("running", Some("auto")));
        assert_eq!(cups.path.as_deref(), Some("/usr/sbin/cupsd -l"));
        assert_eq!(cups.account.as_deref(), Some("root"));
        assert!(cups.can_stop);
        let own = service(&CUPS.replace("User=", "User=lp"), true, "someone").unwrap();
        assert_eq!(own.name, "user/cups.service");
        assert_eq!(own.account.as_deref(), Some("lp"));
        let gone = CUPS.replace("=loaded", "=not-found");
        assert!(service(&gone, false, "root").is_none());
    }

    #[test]
    fn a_name_is_shown_without_its_escapes() {
        for (escaped, name) in [
            (r"app-my\x2dapp@autostart", "app-my-app@autostart"),
            (r"caf\xc3\xa9", "café"),
            (r"odd\xzz", r"odd\xzz"),
            (r"bad\xff", r"bad\xff"),
        ] {
            assert_eq!(unescaped(escaped), name);
        }
    }

    #[test]
    fn a_name_is_a_unit_and_nothing_else() {
        assert!(matches!(
            unit("user/pipewire.service"),
            Ok((true, "pipewire.service"))
        ));
        assert!(matches!(unit("cups.service"), Ok((false, "cups.service"))));
        for name in ["--now.service", "*.service", "cups", "a/b.service", "user/"] {
            assert!(unit(name).is_err(), "{name}");
        }
    }

    #[test]
    fn what_systemctl_said_tells_the_failure() {
        assert!(matches!(
            failure("Failed to stop a.service: Unit a.service not loaded."),
            ActionError::NotFound
        ));
        assert!(matches!(
            failure("Failed to start a.service: Interactive authentication required."),
            ActionError::AccessDenied
        ));
        assert!(matches!(
            failure("Job for a.service failed"),
            ActionError::Failed
        ));
    }
}
