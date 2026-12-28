//! What the desktop is set to: a dark or light appearance, motion, and how
//! fast a double click is. Read from the settings portal, which tells every
//! change; without a portal the values are asked for once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, Once, OnceLock};
use std::time::Duration;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

const APPEARANCE: &str = "org.freedesktop.appearance";
const INTERFACE: &str = "org.gnome.desktop.interface";
const MOUSE: &str = "org.gnome.desktop.peripherals.mouse";

/// How long the first question waits for the portal, which may be starting.
const PATIENCE: Duration = Duration::from_millis(400);

static DARK: AtomicBool = AtomicBool::new(false);
static STILL: AtomicBool = AtomicBool::new(false);
static DOUBLE_CLICK_MS: AtomicU32 = AtomicU32::new(400);

static READ: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static CHANGED: OnceLock<Box<dyn Fn(bool) + Send + Sync>> = OnceLock::new();

pub(crate) fn dark() -> bool {
    ready();
    DARK.load(Ordering::Relaxed)
}

pub(crate) fn motion() -> bool {
    ready();
    !STILL.load(Ordering::Relaxed)
}

pub(crate) fn double_click() -> Duration {
    ready();
    Duration::from_millis(DOUBLE_CLICK_MS.load(Ordering::Relaxed).into())
}

/// Tells of every later change between light and dark.
pub(crate) fn on_dark_changed(told: impl Fn(bool) + Send + Sync + 'static) {
    let _ = CHANGED.set(Box::new(told));
}

fn ready() {
    static START: Once = Once::new();
    START.call_once(|| {
        let started = std::thread::Builder::new()
            .name("argus-desktop".into())
            .spawn(|| {
                let watched = watch();
                if watched.is_err() && !*READ.0.lock().unwrap() {
                    ask_once();
                    settle();
                }
            });
        if started.is_err() {
            settle();
        }
    });
    let read = READ.0.lock().unwrap();
    let _ = READ.1.wait_timeout_while(read, PATIENCE, |read| !*read);
}

fn settle() {
    *READ.0.lock().unwrap() = true;
    READ.1.notify_all();
}

fn watch() -> zbus::Result<()> {
    let bus = Connection::session()?;
    let portal = Proxy::new(
        &bus,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )?;
    let changes = portal.receive_signal("SettingChanged")?;
    let all: HashMap<String, HashMap<String, OwnedValue>> =
        portal.call("ReadAll", &(vec![APPEARANCE, INTERFACE, MOUSE],))?;
    // The common namespace last: it wins over GNOME's own.
    for namespace in [MOUSE, INTERFACE, APPEARANCE] {
        for (key, value) in all.get(namespace).into_iter().flatten() {
            take(namespace, key, value);
        }
    }
    settle();
    for change in changes {
        let body = change.body();
        if let Ok((namespace, key, value)) = body.deserialize::<(&str, &str, Value)>() {
            let before = DARK.load(Ordering::Relaxed);
            take(namespace, key, &value);
            let now = DARK.load(Ordering::Relaxed);
            if now != before
                && let Some(told) = CHANGED.get()
            {
                told(now);
            }
        }
    }
    Ok(())
}

fn take(namespace: &str, key: &str, value: &Value<'_>) {
    match (namespace, key, value) {
        (APPEARANCE, "color-scheme", Value::U32(scheme)) => {
            DARK.store(*scheme == 1, Ordering::Relaxed);
        }
        (APPEARANCE, "reduced-motion", Value::U32(reduced)) if *reduced != 0 => {
            STILL.store(true, Ordering::Relaxed);
        }
        (INTERFACE, "color-scheme", Value::Str(scheme)) => {
            DARK.store(scheme.as_str() == "prefer-dark", Ordering::Relaxed);
        }
        (INTERFACE, "enable-animations", Value::Bool(on)) => {
            STILL.store(!on, Ordering::Relaxed);
        }
        (MOUSE, "double-click", Value::I32(ms)) if (100..=2000).contains(ms) => {
            DOUBLE_CLICK_MS.store(*ms as u32, Ordering::Relaxed);
        }
        _ => {}
    }
}

/// `gsettings`, for a desktop without the portal.
fn ask_once() {
    let ask = |key| {
        let output = std::process::Command::new("gsettings")
            .args(["get", INTERFACE, key])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let dark = ask("color-scheme").is_some_and(|scheme| scheme.contains("prefer-dark"))
        || ask("gtk-theme").is_some_and(|theme| theme.to_ascii_lowercase().contains("-dark"));
    DARK.store(dark, Ordering::Relaxed);
    STILL.store(
        ask("enable-animations").is_some_and(|on| on == "false"),
        Ordering::Relaxed,
    );
}

#[cfg(test)]
mod tests {
    use super::{APPEARANCE, DARK, INTERFACE, MOUSE, Ordering, STILL, take};
    use zbus::zvariant::Value;

    #[test]
    fn settings_are_taken_from_both_namespaces() {
        take(INTERFACE, "color-scheme", &Value::from("prefer-dark"));
        assert!(DARK.load(Ordering::Relaxed));
        take(APPEARANCE, "color-scheme", &Value::from(2_u32));
        assert!(!DARK.load(Ordering::Relaxed));
        take(INTERFACE, "enable-animations", &Value::from(false));
        assert!(STILL.load(Ordering::Relaxed));
        // A value of another type, or out of bounds, changes nothing.
        take(APPEARANCE, "color-scheme", &Value::from("prefer-dark"));
        take(MOUSE, "double-click", &Value::from(5_i32));
        assert!(!DARK.load(Ordering::Relaxed));
        assert_eq!(super::DOUBLE_CLICK_MS.load(Ordering::Relaxed), 400);
    }
}
