//! Linux integration: the main window as the host addresses it, the
//! system's appearance and motion, and what the desktop offers instead of the
//! Windows calls the interface makes. The window is addressed through X11
//! (`x11`), under Wayland through XWayland (`preferred_windowing`).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use gpui_kit::gpui::{Size, px};
use gpui_kit::{App, Window};

use crate::{
    Options,
    native_runtime::{Host, HostEvent, WindowPickOutcome},
};

static STOP_AFTER_INSTALLED: AtomicBool = AtomicBool::new(false);
static SIGNALS_INSTALLED: AtomicBool = AtomicBool::new(false);
/// The X11 window id of the main window, as the X server numbers it;
/// 0 on Wayland (no X11 window) or before `attach_window` has run.
static X_WINDOW: AtomicU32 = AtomicU32::new(0);
/// The always-on-top state last asked for, applied at attach time when
/// it was asked for before the window existed.
static TOPMOST: AtomicBool = AtomicBool::new(false);

pub(crate) mod desktop;
#[path = "file_picker_linux.rs"]
pub(crate) mod file_picker;
mod signals;
pub(crate) mod x11;

/// The main window's X11 number; 0 when there is none.
pub(crate) fn x_window_id() -> u32 {
    X_WINDOW.load(Ordering::Relaxed)
}

/// The window's X11 number; 0 for a window of Wayland's own.
pub(crate) fn window_id(window: &Window) -> u32 {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return 0;
    };
    match handle.as_raw() {
        RawWindowHandle::Xcb(xcb) => xcb.window.get(),
        RawWindowHandle::Xlib(xlib) => xlib.window as u32,
        _ => 0,
    }
}

/// Starts the `--stop-after` timer, if asked for one.
pub(crate) fn install_stop_after(host: &Host, options: &Options) {
    let Some(seconds) = options.stop_after else {
        return;
    };
    if STOP_AFTER_INSTALLED.swap(true, Ordering::Relaxed) {
        return;
    }
    let host = host.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(seconds));
        crate::exit_now(&host);
    });
}

/// What closing the main window does: with "close to tray" on it goes to the
/// tray, as long as an icon there brings it back; otherwise Argus exits as
/// the tray's Exit does, with the settings saved and monitor windows closed.
pub(crate) fn close_main_window(host: &Host, window: &mut Window) {
    if !host.settings().get().close_to_tray || !crate::shell::tray_available() {
        host.exit(0);
    } else if x_window_id() == 0 {
        window.minimize_window();
    } else if let Some(main) = host.get_window("main") {
        crate::shell::hide_main(&main);
    }
}

pub(crate) fn attach_window(host: &Host, options: &Options, window: &mut Window, cx: &mut App) {
    host.bind_window();
    crate::instance::note_host(host.clone());
    let xid = window_id(window);
    X_WINDOW.store(xid, Ordering::Relaxed);
    crate::shell::attach(host, options.hidden);
    if xid != 0 && TOPMOST.load(Ordering::Relaxed) {
        x11::set_above(xid, true);
    }
    // The window itself never goes away here: it is hidden, or Argus exits.
    let close_host = host.clone();
    window.on_window_should_close(cx, move |window, _| {
        close_main_window(&close_host, window);
        false
    });
    install_stop_after(host, options);
    if !SIGNALS_INSTALLED.swap(true, Ordering::Relaxed) {
        let host = host.clone();
        signals::on_end(move || crate::exit_now(&host));
    }
    if !options.test
        && let Ok(dir) = host.path().app_config_dir()
    {
        let file = dir.join("preferences.json");
        if xid == 0
            && let Some(saved) = argus_app::preferences::window(&file)
        {
            // The compositor keeps the position to itself.
            let [left, top, right, bottom] = saved.rect;
            if right > left && bottom > top {
                window.resize(Size {
                    width: px((right - left) as f32),
                    height: px((bottom - top) as f32),
                });
            }
        }
        crate::window_state::install(xid, file);
    }
    if !options.test
        && let Some(native) = host.get_window("main")
    {
        crate::shell::hotkey::init(host, &native);
    }
    if (!options.test || crate::shell::test_tray_delay().is_some())
        && let Err(error) = crate::shell::build_tray(host)
    {
        log::warn!("tray: {}", argus_core::diagnostics::io(&error));
    }
}

/// Keeps the main window above the others; Wayland has no such state for the
/// windows of programs.
pub(crate) fn keep_on_top(_host: &Host, on: bool) {
    TOPMOST.store(on, Ordering::Relaxed);
    if x_window_id() != 0 {
        x11::set_above(x_window_id(), on);
    }
}

/// Shows a test instance's window beneath the others, without activating it.
pub(crate) fn show_beneath(
    window: &Window,
    bounds: gpui_kit::gpui::Bounds<gpui_kit::gpui::Pixels>,
) {
    let bounds = bounds.to_device_pixels(window.scale_factor());
    x11::place(
        window_id(window),
        (bounds.origin.x.into(), bounds.origin.y.into()),
        (bounds.size.width.into(), bounds.size.height.into()),
        x11::Level::Below,
    );
}

/// Window managers colour the frames of windows by the system's appearance.
pub(crate) fn dark_frame(_window: &Window, _dark: bool) {}

pub(crate) fn supports_backdrop() -> bool {
    false
}

pub(crate) fn is_dark(theme: crate::settings::Theme) -> bool {
    match theme {
        crate::settings::Theme::Dark => true,
        crate::settings::Theme::Light => false,
        crate::settings::Theme::System => system_dark_now(),
    }
}

/// Whether the system is set to a dark appearance; kept, so cheap to ask.
pub(crate) fn system_dark_now() -> bool {
    desktop::dark()
}

pub(crate) fn system_motion() -> bool {
    desktop::motion()
}

pub(crate) fn process_window(_pid: u32) -> Option<argus_core::app_windows::ProcessWindow> {
    None
}

/// The crosshair window picker does not exist here: end the request without
/// a pick rather than leave the interface waiting.
pub(crate) fn start_window_picker(host: &Host) {
    host.emit(HostEvent::WindowPicked(WindowPickOutcome::Cancelled));
}

pub(crate) fn cancel_window_picker(host: &Host) {
    host.emit(HostEvent::WindowPicked(WindowPickOutcome::Cancelled));
}

pub(crate) fn double_click_time() -> std::time::Duration {
    desktop::double_click()
}

/// How far the pointer may move between the clicks of a double click,
/// physical pixels each way: GTK's own distance.
pub(crate) fn double_click_distance() -> (i32, i32) {
    (5, 5)
}

/// The placement of the window `handle` names: windows of other processes
/// are not tracked here (`process_window` finds none), so none.
pub(crate) fn window_state(_handle: isize) -> Option<argus_core::app_windows::WindowState> {
    None
}

/// The display server the main window connects to. The Linux host's window
/// integration (show and toggle from the tray and the hotkey, keep on top,
/// the saved position) goes through X11, which a Wayland compositor does not
/// offer to clients: under a Wayland session that also runs XWayland, Argus
/// connects through XWayland. `ARGUS_WAYLAND=1` keeps the native Wayland
/// connection. Only Argus's own connection changes: the programs it starts
/// keep the session's environment.
pub(crate) fn preferred_windowing() -> Option<gpui_kit::gpui::WindowingRequest> {
    use gpui_kit::gpui::{GraphicalEnvironment, WindowingRequest};
    let environment = GraphicalEnvironment::detect();
    let wayland_wanted = std::env::var_os("ARGUS_WAYLAND").is_some_and(|value| value == "1");
    if wayland_wanted || environment.wayland_display.is_none() || environment.x11_display.is_none()
    {
        return None;
    }
    log::info!("windowing: X11 through XWayland (ARGUS_WAYLAND=1 keeps Wayland)");
    Some(WindowingRequest::Windowed(GraphicalEnvironment {
        wayland_display: None,
        ..environment
    }))
}

/// There is no kernel driver here; temperatures and fans come from hwmon.
pub(crate) const KERNEL_SENSORS_SUPPORTED: bool = false;

/// The session has no display server to open a window on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NonInteractiveSession;

impl std::fmt::Display for NonInteractiveSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot start Argus in a non-interactive session")
    }
}

pub(crate) fn require_interactive_desktop() -> Result<(), NonInteractiveSession> {
    Ok(())
}
