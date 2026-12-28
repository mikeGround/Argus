//! Where the main window was, in the shared preferences file: its area in
//! screen pixels and whether it was maximized, read and given back through
//! X11. On Wayland only the size is known (`platform::wayland`), and the
//! platform restores it.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::platform::{wayland, x11};
use argus_app::preferences::WindowPlacement;

static FILE: OnceLock<PathBuf> = OnceLock::new();

/// Puts the window where it was left, and notes the file for `flush`.
pub fn install(window: u32, file: PathBuf) {
    if window != 0
        && let Some(saved) = argus_app::preferences::window(&file)
        && on_a_display(saved.rect)
    {
        x11::restore(window, saved.rect, saved.maximized);
    }
    let _ = FILE.set(file);
}

/// Whether enough of the title bar is on a display to take hold of.
fn on_a_display([left, top, right, _]: [i32; 4]) -> bool {
    const HOLD: i32 = 80;
    x11::screens().iter().any(|screen| {
        let [l, t, r, b] = screen.work;
        right.min(r) - left.max(l) >= HOLD && top >= t - HOLD && top < b - HOLD
    })
}

/// Saves where the window is. One minimized or hidden keeps the place saved
/// before: its own is not to be trusted then.
pub fn flush() {
    let Some(file) = FILE.get() else {
        return;
    };
    let placement = if wayland::attached() {
        wayland::size().map(|([width, height], maximized)| {
            // The place an X11 session left is kept for the next one.
            let [left, top, ..] =
                argus_app::preferences::window(file).map_or([0; 4], |saved| saved.rect);
            ([left, top, left + width, top + height], maximized)
        })
    } else {
        x11::placement(crate::platform::x_window_id())
    };
    let Some((rect, maximized)) = placement else {
        return;
    };
    if let Err(error) =
        argus_app::preferences::save_window(file, WindowPlacement { rect, maximized })
    {
        log::warn!(
            "save window placement: {}",
            argus_core::diagnostics::io(&error)
        );
    }
}
