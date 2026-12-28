//! The hotkey that shows or hides Argus: a change is registered first, then
//! made in the settings and saved, and undone when it cannot be, as on
//! Windows (`shell::hotkey` there). The keys are asked for
//! from the desktop on Wayland (`portal`) and from the X server in a session
//! of its own (`grab`).

use std::time::Duration;

use crate::hotkey::{Accelerator, HotkeyError, RegisterError, Registrar, Staged, parse};
use crate::native_runtime::{Host, HostEvent, NativeWindow};
use crate::settings::{SettingsStore, Unsaved};

use super::{grab, keys, portal};

const SUSPEND_LIMIT: Duration = Duration::from_secs(60);

struct System;

/// Whether the session is Wayland's, also where Argus itself goes through
/// XWayland.
fn on_wayland() -> bool {
    static WAYLAND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WAYLAND
        .get_or_init(|| std::env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty()))
}

impl Registrar for System {
    fn register(&mut self, a: &Accelerator) -> Result<(), RegisterError> {
        if on_wayland() {
            portal::register(a)
        } else {
            grab::register(a)
        }
    }

    fn unregister(&mut self, a: &Accelerator) {
        if on_wayland() {
            portal::unregister(a);
        } else {
            grab::unregister(a);
        }
    }
}

/// Registers the saved hotkey.
pub fn init(app: &Host, _window: &NativeWindow) {
    let _ = crate::hotkey::LAYOUT.set(crate::hotkey::KeyboardLayout {
        typing: keys::typing,
        printed: keys::printed,
    });
    let store = app.settings();
    let saved = store.get().hotkey;
    if let Ok(a) = parse(&saved) {
        store.amend(move |settings| settings.hotkey = a.canonical());
    }
    let state = app.hotkey();
    let mut hotkey = state.0.lock().unwrap();
    hotkey.restore(&mut System, saved_hotkey(store).as_deref());
    if let Some(e) = hotkey.error() {
        log::warn!("hotkey not registered: {}", e.summary());
    }
}

/// The desktop did not grant the combination it was asked for.
pub(super) fn refused(a: &Accelerator, code: u32) {
    let (Some(app), a) = (super::HOST.get().cloned(), *a) else {
        return;
    };
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let failed =
            handle
                .hotkey()
                .0
                .lock()
                .unwrap()
                .refused(&mut System, &a, RegisterError::Os(code));
        if failed {
            handle.emit(HostEvent::HotkeyChanged);
        }
    });
}

fn saved_hotkey(store: &SettingsStore) -> Option<String> {
    let settings = store.get();
    (settings.hotkey_enabled && !store.unread()).then_some(settings.hotkey)
}

fn refuse_unread(app: &Host, what: &str) -> Result<(), HotkeyError> {
    if app.settings().unread() {
        log::warn!("hotkey not {what}: the saved settings could not be read at start");
        return Err(HotkeyError::SaveFailed);
    }
    Ok(())
}

pub fn error(app: &Host) -> Option<HotkeyError> {
    app.hotkey().0.lock().unwrap().error().cloned()
}

/// A hotkey change registered and made in the settings: `unsaved` is
/// saved off the main thread, then `finish` completes the change.
pub struct HotkeyChange {
    pub unsaved: Unsaved,
    pub finish: HotkeyFinish,
}

pub struct HotkeyFinish {
    staged: Staged,
    before: (String, bool),
    after: (String, bool),
    what: &'static str,
}

impl HotkeyChange {
    fn new(app: &Host, staged: Staged, after: (String, bool), what: &'static str) -> Self {
        let store = app.settings();
        let settings = store.get();
        let before = (settings.hotkey, settings.hotkey_enabled);
        let value = after.clone();
        let unsaved = store.change(move |s| {
            s.hotkey.clone_from(&value.0);
            s.hotkey_enabled = value.1;
        });
        Self {
            unsaved,
            finish: HotkeyFinish {
                staged,
                before,
                after,
                what,
            },
        }
    }
}

impl HotkeyFinish {
    pub fn run(
        self,
        app: &Host,
        saved: std::io::Result<()>,
    ) -> (Result<(), HotkeyError>, Option<Unsaved>) {
        let result = app
            .hotkey()
            .0
            .lock()
            .unwrap()
            .finish(&mut System, self.staged, saved.is_ok());
        let Err(e) = &result else {
            return (result, None);
        };
        log::warn!("hotkey not {}: {}", self.what, e.summary());
        let (before, after) = (self.before, self.after);
        let undo = app.settings().change(move |s| {
            if s.hotkey == after.0 && s.hotkey_enabled == after.1 {
                s.hotkey.clone_from(&before.0);
                s.hotkey_enabled = before.1;
            }
        });
        (result, Some(undo))
    }
}

pub fn set(app: &Host, text: &str) -> Result<HotkeyChange, HotkeyError> {
    refuse_unread(app, "changed")?;
    let staged = app
        .hotkey()
        .0
        .lock()
        .unwrap()
        .stage_change(&mut System, text);
    let (staged, canonical) =
        staged.inspect_err(|e| log::warn!("hotkey not changed: {}", e.summary()))?;
    Ok(HotkeyChange::new(app, staged, (canonical, true), "changed"))
}

pub fn set_enabled(app: &Host, enabled: bool) -> Result<HotkeyChange, HotkeyError> {
    refuse_unread(app, "turned on or off")?;
    let saved = app.settings().get().hotkey;
    let staged = app
        .hotkey()
        .0
        .lock()
        .unwrap()
        .stage_enabled(&mut System, enabled, &saved);
    let staged =
        staged.inspect_err(|e| log::warn!("hotkey not turned on or off: {}", e.summary()))?;
    Ok(HotkeyChange::new(
        app,
        staged,
        (saved, enabled),
        "turned on or off",
    ))
}

pub fn suspend(app: &Host) {
    let generation = {
        let mut hotkey = app.hotkey().0.lock().unwrap();
        hotkey.suspend(&mut System);
        hotkey.generation()
    };
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(SUSPEND_LIMIT);
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let stale = {
                let hotkey = handle.hotkey().0.lock().unwrap();
                !hotkey.suspended() || hotkey.generation() != generation
            };
            if !stale && resume(&handle) {
                handle.emit(HostEvent::HotkeyChanged);
            }
        });
    });
}

pub fn resume(app: &Host) -> bool {
    let saved = saved_hotkey(app.settings());
    app.hotkey()
        .0
        .lock()
        .unwrap()
        .restore(&mut System, saved.as_deref())
}

pub fn resume_if_suspended(app: &Host) {
    let suspended = app.hotkey().0.lock().unwrap().suspended();
    if suspended && resume(app) {
        app.emit(HostEvent::HotkeyChanged);
    }
}

/// Tries again what failed; not what the user turned down, or the desktop's
/// question would come back each time the window is shown.
pub fn retry_failed(app: &Host) {
    let failed = |app: &Host| {
        let hotkey = app.hotkey().0.lock().unwrap();
        !hotkey.suspended()
            && matches!(
                hotkey.error(),
                Some(error) if matches!(error, HotkeyError::Taken { .. })
                    || matches!(error, HotkeyError::Failed { code, .. } if *code != portal::REFUSED)
            )
    };
    if failed(app) {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            if failed(&handle) && resume(&handle) {
                handle.emit(HostEvent::HotkeyChanged);
            }
        });
    }
}
