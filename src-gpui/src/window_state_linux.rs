//! Where the main window was, in the shared preferences file: its area in
//! screen pixels and whether it was maximized, read and given back through
//! X11. On Wayland only the size is known (`platform::wayland`), and the
//! platform restores it.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::platform::wayland;
use crate::platform::x11::{self, Rect};
use argus_app::preferences::WindowPlacement;

static FILE: OnceLock<PathBuf> = OnceLock::new();

/// Puts the window where it was left, or on the nearest display when its title
/// bar is on none any more, and notes the file for `flush`. Displays that go
/// while Argus runs are the window manager's to deal with.
pub fn install(window: u32, file: PathBuf) {
    if window != 0
        && let Some(saved) = argus_app::preferences::window(&file)
    {
        let works: Vec<Rect> = x11::screens().iter().map(|screen| screen.work).collect();
        x11::restore(window, within_reach(saved.rect, &works), saved.maximized);
    }
    let _ = FILE.set(file);
}

/// Whether enough of the title bar is in the work area to take hold of.
fn reachable([left, top, right, _]: Rect, [l, t, r, b]: Rect) -> bool {
    const HOLD: i32 = 80;
    right.min(r) - left.max(l) >= HOLD.min(right - left) && top >= t - 8 && top < b - HOLD
}

/// `rect` as it is while its title bar can be reached in one of the work
/// areas; otherwise moved into the nearest one, and made to fit there.
fn within_reach(rect: Rect, works: &[Rect]) -> Rect {
    if works.iter().any(|&work| reachable(rect, work)) {
        return rect;
    }
    let [left, top, right, bottom] = rect;
    let gap =
        |low: i32, high: i32, from: i32, to: i32| i64::from((low - to).max(from - high).max(0));
    let away = |&[l, t, r, b]: &Rect| gap(l, r, left, right).pow(2) + gap(t, b, top, bottom).pow(2);
    let Some(&[l, t, r, b]) = works.iter().min_by_key(|work| away(work)) else {
        return rect;
    };
    let (width, height) = ((right - left).min(r - l), (bottom - top).min(b - t));
    let (x, y) = (left.min(r - width).max(l), top.min(b - height).max(t));
    [x, y, x + width, y + height]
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

#[cfg(test)]
mod tests {
    use super::within_reach;

    const WORK: [i32; 4] = [0, 30, 1920, 1080];
    const RIGHT: [i32; 4] = [1920, 0, 3840, 1080];

    #[test]
    fn a_window_within_reach_stays() {
        for rect in [
            [100, 100, 1300, 900],
            [-200, 30, 1000, 830],
            [1800, 40, 3000, 840],
        ] {
            assert_eq!(within_reach(rect, &[WORK, RIGHT]), rect);
        }
        assert_eq!(
            within_reach([9000, 0, 9800, 600], &[]),
            [9000, 0, 9800, 600]
        );
    }

    #[test]
    fn a_window_out_of_reach_goes_to_the_nearest_display() {
        let left = [4000, 100, 5200, 900];
        assert_eq!(within_reach(left, &[WORK, RIGHT]), [2640, 100, 3840, 900]);
        assert_eq!(within_reach(left, &[WORK]), [720, 100, 1920, 900]);
        // Its title bar above the work area, and larger than that.
        assert_eq!(within_reach([0, -900, 2600, 600], &[WORK]), WORK);
        // Only the top edge shows.
        assert_eq!(
            within_reach([100, 1070, 1300, 1870], &[WORK]),
            [100, 280, 1300, 1080]
        );
    }
}
