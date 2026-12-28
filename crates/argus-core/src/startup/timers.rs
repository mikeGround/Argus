//! What systemd starts on a schedule or a while after the system: the timers
//! of the system and of the account that can be switched on and off. They take
//! the place of Windows' scheduled tasks, under the same locations.

use std::collections::HashMap;

use super::StartupItem;
use crate::actions::ActionError;
use crate::services::linux as systemd;

const USER: &str = "userTask";
const SYSTEM: &str = "commonTask";

fn fields(block: &str) -> HashMap<&str, Vec<&str>> {
    let mut fields: HashMap<&str, Vec<&str>> = HashMap::new();
    for (key, value) in block.lines().filter_map(|line| line.split_once('=')) {
        fields.entry(key).or_default().push(value);
    }
    fields
}

/// When a timer goes off: at times of the day, or counted from the start of
/// the system or of the account's session.
fn triggers(fields: &HashMap<&str, Vec<&str>>) -> Vec<&'static str> {
    let any = |key: &str, of: &[&str]| {
        fields.get(key).is_some_and(|values| {
            values
                .iter()
                .any(|value| of.iter().any(|name| value.contains(name)))
        })
    };
    let mut triggers = Vec::new();
    if any("TimersMonotonic", &["OnBootUSec=", "OnActiveUSec="]) {
        triggers.push("boot");
    }
    if any("TimersMonotonic", &["OnStartupUSec="]) {
        triggers.push("logon");
    }
    if any("TimersCalendar", &["OnCalendar="]) {
        triggers.push("time");
    }
    triggers
}

fn list_of(user: bool) -> Result<Vec<StartupItem>, ActionError> {
    let units = systemd::read(
        user,
        &["list-unit-files", "--type=timer", "--no-legend", "--plain"],
    )?;
    // The others follow other units, and have no switch of their own.
    let units: Vec<&str> = units
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (unit, state) = (fields.next()?, fields.next()?);
            (matches!(state, "enabled" | "disabled") && !unit.contains("@.")).then_some(unit)
        })
        .collect();
    if units.is_empty() {
        return Ok(Vec::new());
    }
    let mut arguments = vec![
        "show",
        "--no-pager",
        "--property=Id,Description,UnitFileState,Unit,TimersCalendar,TimersMonotonic",
        "--",
    ];
    arguments.extend(&units);
    let timers = systemd::read(user, &arguments)?;
    let timers: Vec<_> = timers.split("\n\n").map(fields).collect();
    let first = |fields: &HashMap<&str, Vec<&str>>, key: &str| {
        fields
            .get(key)
            .and_then(|values| values.first())
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty())
    };
    let started: Vec<String> = timers.iter().filter_map(|t| first(t, "Unit")).collect();
    let mut arguments = vec!["show", "--no-pager", "--property=Id,ExecStart", "--"];
    arguments.extend(started.iter().map(String::as_str));
    let commands = if started.is_empty() {
        String::new()
    } else {
        systemd::read(user, &arguments)?
    };
    let commands: HashMap<String, String> = commands
        .split("\n\n")
        .map(fields)
        .filter_map(|service| {
            let line = systemd::command_line(service.get("ExecStart")?.first()?)?.to_owned();
            Some((first(&service, "Id")?, line))
        })
        .collect();
    let location = if user { USER } else { SYSTEM };
    Ok(timers
        .iter()
        .filter_map(|timer| {
            let id = first(timer, "Id")?;
            let stem = id.strip_suffix(".timer")?;
            let command = first(timer, "Unit")
                .and_then(|unit| commands.get(&unit).cloned())
                .unwrap_or_default();
            let path = command
                .split_whitespace()
                .next()
                .filter(|program| program.starts_with('/'))
                .map(str::to_owned);
            Some(StartupItem {
                id: format!("{location}|{id}"),
                name: systemd::unescaped(stem),
                entry: id.clone(),
                exists: path
                    .as_ref()
                    .is_none_or(|path| std::path::Path::new(path).exists()),
                path,
                command,
                location,
                triggers: triggers(timer),
                machine: !user,
                enabled: first(timer, "UnitFileState").as_deref() == Some("enabled"),
                blocked: None,
                publisher: None,
                description: first(timer, "Description").filter(|text| *text != id),
                icon: None,
            })
        })
        .collect())
}

/// Every timer with a switch; none where there is no systemd.
pub fn list() -> Vec<StartupItem> {
    [false, true]
        .into_iter()
        .flat_map(|user| list_of(user).unwrap_or_default())
        .collect()
}

/// Switches the timer an ID names, now and for the next start. None when the
/// ID names no timer.
pub fn set_enabled(id: &str, enabled: bool) -> Option<Result<(), ActionError>> {
    let (location, unit) = id.split_once('|')?;
    let user = match location {
        USER => true,
        SYSTEM => false,
        _ => return None,
    };
    let named = unit.ends_with(".timer")
        && !unit.starts_with('-')
        && !unit.contains(['/', '*', '?', '[', ' ']);
    if !named {
        return Some(Err(ActionError::NotFound));
    }
    let verb = if enabled { "enable" } else { "disable" };
    Some(systemd::change(user, &[verb, "--now", "--", unit]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timer_tells_when_it_goes_off() {
        let timer = fields(
            "Id=a.timer\nTimersCalendar={ OnCalendar=*-*-* 06,18:00:00 ; next_elapse=n/a }\n\
             TimersMonotonic={ OnUnitActiveUSec=1d ; next_elapse=1h }\n\
             TimersMonotonic={ OnBootUSec=15min ; next_elapse=15min }",
        );
        assert_eq!(triggers(&timer), ["boot", "time"]);
        assert!(triggers(&fields("Id=a.timer")).is_empty());
    }

    #[test]
    fn only_a_timer_is_switched() {
        assert!(set_enabled("userAutostart|a.desktop", true).is_none());
        for id in [
            "userTask|a.service",
            "userTask|--x.timer",
            "commonTask|../a.timer",
        ] {
            assert!(matches!(
                set_enabled(id, true),
                Some(Err(ActionError::NotFound))
            ));
        }
    }
}
