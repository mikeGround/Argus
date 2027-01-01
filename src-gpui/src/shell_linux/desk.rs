//! The desktop monitor's window on Linux: it rests under the other windows
//! (`x11::rest_beneath`), placed, dragged and made translucent through X11. On Wayland
//! itself no program may place its windows, so there it stays where the
//! compositor puts it. The interface draws its content and passes the
//! pointer on (`frontend::monitors`).

mod hover;

pub(crate) use hover::{
    Placed, Spot, hovered, left, over, set_spots, shown_rect, spot, spot_count,
};

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::{HOST, WindowHandle, show_main};
use crate::native_runtime::{DeskMenuAction, DesktopMonitorEvent, Fixed, HostEvent, Stretch};
use crate::platform::x11::{self, Level, Rect};
use crate::settings::DesktopMonitor;

/// How far from an edge the pointer takes hold of it, pixels at 100 %.
const GRIP: f32 = 6.;
/// How far the pointer travels before a press becomes a drag, pixels.
const TRAVEL: i32 = 4;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// How long a window that lost its size again is left with the one it has.
const REFIT_PAUSE: Duration = Duration::from_secs(2);

static SCALE: AtomicU32 = AtomicU32::new(1f32.to_bits());
static LOCKED: AtomicBool = AtomicBool::new(false);
static STRETCHES: AtomicBool = AtomicBool::new(false);
static PRESS: Mutex<Option<Press>> = Mutex::new(None);
static CLICKED: Mutex<Option<Instant>> = Mutex::new(None);
/// A press on the window: where the pointer and the window were, the edge
/// across from the one held, and whether it has moved anything yet.
#[derive(Clone, Copy)]
struct Press {
    pointer: (i32, i32),
    area: Rect,
    held: Option<Fixed>,
    moved: bool,
}

impl Press {
    fn stretch(&self, x: i32, work: Rect, done: bool) -> Option<Stretch> {
        let fixed = self.held?;
        let width = self.area[2] - self.area[0];
        let travel = x - self.pointer.0;
        let (wanted, room) = match fixed {
            Fixed::Left(left) => (width + travel, work[2] - left),
            Fixed::Right(right) => (width - travel, right - work[0]),
        };
        Some(Stretch {
            fixed,
            width: wanted.min(room).max(1),
            done,
        })
    }
}

/// The edge the pointer at `x` takes hold of, by the edge across from it.
fn grip(x: i32, left: i32, width: i32, reach: i32) -> Option<Fixed> {
    let within = x - left;
    if !(0..width).contains(&within) || width < 4 * reach {
        None
    } else if within < reach {
        Some(Fixed::Right(left + width))
    } else if within >= width - reach {
        Some(Fixed::Left(left))
    } else {
        None
    }
}

fn emit(event: DesktopMonitorEvent) {
    if let Some(host) = HOST.get() {
        host.emit(HostEvent::DesktopMonitor(event));
    }
}

/// Physical pixels to a logical one in the monitor's window.
pub(super) fn scale() -> f32 {
    f32::from_bits(SCALE.load(Ordering::Relaxed))
}

/// A button went down on the monitor, `scale` pixels to a logical one.
pub(crate) fn pressed(window: WindowHandle, scale: f32) {
    hover::pressed();
    let (Some(pointer), Some(area)) = (x11::pointer(), x11::area(window.id())) else {
        return;
    };
    let held = STRETCHES
        .load(Ordering::Relaxed)
        .then(|| {
            let reach = (GRIP * scale).round() as i32;
            grip(pointer.0, area[0], area[2] - area[0], reach)
        })
        .flatten();
    *PRESS.lock().unwrap() = Some(Press {
        pointer,
        area,
        held,
        moved: false,
    });
}

/// The pointer moved with the button held: the window follows it, inside the
/// work area of the display under the pointer.
pub(crate) fn dragged(window: WindowHandle) {
    let mut press = PRESS.lock().unwrap();
    let Some(press) = press.as_mut().filter(|_| !LOCKED.load(Ordering::Relaxed)) else {
        return;
    };
    let Some((x, y)) = x11::pointer() else {
        return;
    };
    let (dx, dy) = (x - press.pointer.0, y - press.pointer.1);
    if !press.moved && dx.abs().max(dy.abs()) < TRAVEL {
        return;
    }
    let Some(work) = work_area(x, y) else {
        return;
    };
    press.moved = true;
    if let Some(stretch) = press.stretch(x, work, false) {
        emit(DesktopMonitorEvent::Stretch(stretch));
        return;
    }
    let [left, top, right, bottom] = press.area;
    let (x, y) = inside(left + dx, top + dy, right - left, bottom - top, work);
    x11::move_to(window.id(), x, y);
}

/// The button went up: a drag ends, or a second click shows Argus.
pub(crate) fn released(window: WindowHandle) {
    let Some(press) = PRESS.lock().unwrap().take() else {
        return;
    };
    if press.moved {
        let stretch = x11::pointer()
            .and_then(|(x, y)| press.stretch(x, work_area(x, y)?, true))
            .map(DesktopMonitorEvent::Stretch);
        let (x, y) = position(window);
        emit(stretch.unwrap_or(DesktopMonitorEvent::Moved([x, y])));
        return;
    }
    let mut clicked = CLICKED.lock().unwrap();
    if clicked
        .take()
        .is_some_and(|at| at.elapsed() <= DOUBLE_CLICK)
    {
        if let Some(host) = HOST.get() {
            show_main(host);
        }
    } else {
        *clicked = Some(Instant::now());
    }
}

/// A right click opens the monitor's settings, which hold what the menu on
/// Windows has.
pub(crate) fn asked_for_settings() {
    hover::pressed();
    emit(DesktopMonitorEvent::Menu(DeskMenuAction::Settings));
}

/// The window's handle, and a channel that hears of display changes.
pub(crate) fn install(
    window: &gpui_kit::gpui::Window,
) -> (WindowHandle, smol::channel::Receiver<()>) {
    let (sender, changes) = smol::channel::bounded(1);
    // Nothing reports them here; the displays are looked at now and then, for
    // as long as the monitor listens.
    let _ = std::thread::Builder::new()
        .name("argus-displays".into())
        .spawn(move || {
            let mut known = x11::screens();
            while !sender.is_closed() {
                std::thread::sleep(Duration::from_secs(3));
                let now = x11::screens();
                // Under a drag the window stays with the pointer; the change
                // is taken up by a later look.
                let held = PRESS.lock().unwrap().is_some();
                if now != known && !now.is_empty() && !held {
                    known = now;
                    let _ = sender.try_send(());
                }
            }
        });
    let handle = WindowHandle::of(window);
    SCALE.store(window.scale_factor().to_bits(), Ordering::Relaxed);
    hover::installed(handle);
    (handle, changes)
}

/// X11 pop-ups have no frame of the system's.
pub(crate) fn set_framed(_window: WindowHandle, _on: bool) {}

/// The monitor's size, physical pixels, for its logical size at `scale`.
pub(crate) fn client_size(width: f32, height: f32, scale: f32) -> (i32, i32) {
    (
        (width * scale).round() as i32,
        (height * scale).round() as i32,
    )
}

pub(crate) fn client(window: WindowHandle) -> Option<(i32, i32)> {
    let [left, top, right, bottom] = x11::area(window.id())?;
    Some((right - left, bottom - top))
}

/// Whether a window last given `wanted` is to be given it again, being
/// `client` now. `since`: how long ago that was last done.
pub(crate) fn lost_size(
    client: Option<(i32, i32)>,
    wanted: (i32, i32),
    since: Option<Duration>,
) -> bool {
    client.is_some_and(|client| client != wanted) && since.is_none_or(|since| since >= REFIT_PAUSE)
}

/// The display at (x, y), or else the nearest one.
pub(super) fn screen_at(x: i32, y: i32) -> Option<x11::Screen> {
    let away = |low: i32, high: i32, at: i32| i64::from((low - at).max(at - high + 1).max(0));
    x11::screens().into_iter().min_by_key(|screen| {
        let [left, top, right, bottom] = screen.rect;
        away(left, right, x).pow(2) + away(top, bottom, y).pow(2)
    })
}

fn work_area(x: i32, y: i32) -> Option<Rect> {
    screen_at(x, y).map(|screen| screen.work)
}

fn primary_work() -> Option<Rect> {
    x11::screens().into_iter().next().map(|screen| screen.work)
}

/// `width` × `height` at (x, y) moved the least to lie inside `work`; at its
/// top-left corner when it is larger.
fn inside(x: i32, y: i32, width: i32, height: i32, work: Rect) -> (i32, i32) {
    (
        x.min(work[2] - width).max(work[0]),
        y.min(work[3] - height).max(work[1]),
    )
}

/// Where the monitor opens, physical pixels: where it was left, on the
/// display nearest to that, or `margin` inside the top-right corner of the
/// primary display's work area.
pub fn origin(position: Option<[i32; 2]>, width: i32, height: i32, margin: i32) -> (i32, i32) {
    let saved = position.and_then(|[x, y]| Some((x, y, work_area(x, y)?)));
    let (x, y, work) = match saved {
        Some(saved) => saved,
        None => {
            let Some(work) = primary_work() else {
                return (margin, margin);
            };
            (work[2] - width - margin, work[1] + margin, work)
        }
    };
    inside(x, y, width, height, work)
}

/// Keeps the window on a display after the displays changed: where it was
/// left, or in the corner of the display that is the primary one now. Whether
/// it is to be measured and placed again.
pub(crate) fn reposition(window: WindowHandle, saved: Option<[i32; 2]>) -> bool {
    let Some([left, top, right, bottom]) = x11::area(window.id()) else {
        return false;
    };
    if saved.is_none() {
        return true;
    }
    let (x, y) = origin(saved, right - left, bottom - top, 0);
    if (x, y) == (left, top) {
        return false;
    }
    x11::move_to(window.id(), x, y);
    true
}

/// The width of the work area of the display at `at`, or the primary one's.
pub fn work_width(at: Option<(i32, i32)>) -> i32 {
    at.and_then(|(x, y)| work_area(x, y))
        .or_else(primary_work)
        .map_or(1280, |work| work[2] - work[0])
}

/// Where a window at (x, y) goes as it turns `width` × `height`: it keeps its
/// right edge when its middle is on the right half of its display, its left
/// edge otherwise.
pub fn resized(x: i32, y: i32, old_width: i32, width: i32, height: i32) -> (i32, i32) {
    let Some(work) = work_area(x + old_width / 2, y) else {
        return (x, y);
    };
    inside(kept(x, old_width, width, work), y, width, height, work)
}

fn kept(x: i32, old_width: i32, width: i32, work: Rect) -> i32 {
    if x + old_width / 2 > work[0] + (work[2] - work[0]) / 2 {
        x + old_width - width
    } else {
        x
    }
}

/// Where a window of `width` × `height` goes whose left edge is to be at `x`.
pub(crate) fn stretched(x: i32, y: i32, width: i32, height: i32) -> (i32, i32) {
    work_area(x + width / 2, y).map_or((x, y), |work| inside(x, y, width, height, work))
}

pub(crate) fn on_screen(window: WindowHandle) -> bool {
    x11::area(window.id()).is_some_and(|area| {
        work_area(area[0], area[1]).is_some_and(|work| {
            area[0] >= work[0] && area[1] >= work[1] && area[2] <= work[2] && area[3] <= work[3]
        })
    })
}

/// Gives the window its size at (x, y) and the monitor's settings, and shows
/// it without activating it.
pub(crate) fn show(
    window: WindowHandle,
    monitor: &DesktopMonitor,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) {
    LOCKED.store(monitor.locked, Ordering::Relaxed);
    STRETCHES.store(monitor.stretches(), Ordering::Relaxed);
    let window = window.id();
    x11::set_opacity(window, f32::from(monitor.opacity.clamp(10, 100)) / 100.);
    x11::set_click_through(window, monitor.click_through);
    x11::rest_beneath(window);
    x11::place(window, (x, y), (width, height), Level::Below);
}

pub(crate) fn position(window: WindowHandle) -> (i32, i32) {
    x11::area(window.id()).map_or((0, 0), |[left, top, ..]| (left, top))
}

pub(crate) fn visible(window: WindowHandle) -> bool {
    x11::area(window.id()).is_some()
}

#[cfg(test)]
mod tests {
    use super::{Fixed, Press, grip, inside, kept, lost_size};
    use std::time::Duration;

    const WORK: [i32; 4] = [0, 32, 1920, 1080];

    #[test]
    fn a_window_is_moved_the_least_to_fit() {
        assert_eq!(inside(100, 100, 200, 100, WORK), (100, 100));
        assert_eq!(inside(1900, 0, 200, 100, WORK), (1720, 32));
        assert_eq!(inside(50, 50, 4000, 100, WORK), (0, 50));
    }

    #[test]
    fn the_edge_nearest_the_displays_side_stays() {
        assert_eq!(kept(1700, 200, 300, WORK), 1600);
        assert_eq!(kept(10, 200, 300, WORK), 10);
    }

    #[test]
    fn an_edge_is_held_by_the_one_across() {
        assert_eq!(grip(102, 100, 200, 6), Some(Fixed::Right(300)));
        assert_eq!(grip(298, 100, 200, 6), Some(Fixed::Left(100)));
        assert_eq!(grip(200, 100, 200, 6), None);
        assert_eq!(grip(99, 100, 200, 6), None);
    }

    #[test]
    fn a_stretch_ends_at_the_work_area() {
        let press = Press {
            pointer: (300, 50),
            area: [100, 40, 300, 140],
            held: Some(Fixed::Left(100)),
            moved: true,
        };
        assert_eq!(press.stretch(350, WORK, false).unwrap().width, 250);
        assert_eq!(press.stretch(9000, WORK, true).unwrap().width, 1820);
        assert_eq!(press.stretch(-9000, WORK, true).unwrap().width, 1);
    }

    #[test]
    fn a_lost_size_is_given_back_at_intervals() {
        let some = Some((10, 10));
        assert!(lost_size(some, (20, 10), None));
        assert!(!lost_size(some, (20, 10), Some(Duration::from_millis(5))));
        assert!(!lost_size(some, (10, 10), None));
        assert!(!lost_size(None, (10, 10), None));
    }
}
