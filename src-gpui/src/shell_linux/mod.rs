//! Desktop integration on Linux: the main window shown and hidden from
//! anywhere, the tray icon and its menu, the hotkey, and the desktop
//! monitor. The tray and the hotkey go over the session bus. The main window
//! is raised and hidden through Wayland or X11, whichever it is a window of.
//! The desktop monitor and its cards are placed through X11 in both sessions,
//! as Wayland lets no program place its windows.

pub(crate) mod desk;
pub(crate) mod displays;
pub(crate) mod flyout;
mod grab;
pub(crate) mod hotkey;
mod keys;
#[path = "../shell/pixels.rs"]
mod pixels;
mod portal;
pub(crate) mod taskbar;
mod tray;
#[path = "../shell/tray_icon.rs"]
mod tray_icon;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::native_runtime::{Host, HostEvent, NativeWindow, RestoredInfo};
use crate::platform::{wayland, x11};
use crate::sampler::{Control, WindowState};
use crate::settings::{Settings, TaskbarMonitor, Theme, Thresholds};

pub(crate) use crate::tray_anchor::Anchor;
pub(crate) use taskbar::*;

static HOST: OnceLock<Host> = OnceLock::new();
/// Windows of Argus other than the main one that show readings: while one is
/// up, sampling keeps the pace of a window in view.
static FLYOUT: AtomicBool = AtomicBool::new(false);
static CARD: AtomicBool = AtomicBool::new(false);
static DESKTOP_MONITOR: AtomicBool = AtomicBool::new(false);
/// The main window as last told to the interface (`WindowState` as a number).
static VIEW: AtomicU8 = AtomicU8::new(WindowState::Shown as u8);
static HAS_SHOWN: AtomicBool = AtomicBool::new(false);
static PAGE_ASKED: AtomicBool = AtomicBool::new(false);
/// Whether the window went to the tray, and when it went.
static AWAY: Mutex<Option<(bool, Option<Instant>)>> = Mutex::new(None);

/// A window by its X11 number, 0 for one Wayland shows itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowHandle(isize);

impl WindowHandle {
    pub(crate) fn of(window: &gpui_kit::gpui::Window) -> Self {
        Self(crate::platform::window_id(window) as isize)
    }

    pub(crate) fn id(self) -> u32 {
        self.0 as u32
    }
}

fn testing() -> bool {
    static TESTING: OnceLock<bool> = OnceLock::new();
    *TESTING.get_or_init(|| std::env::args().any(|arg| arg == "--test"))
}

pub fn app_title() -> String {
    argus_app::config::app_title()
}

/// Opens a web address in the default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    argus_app::tasks::open(url).map_err(|error| argus_core::os_message::io_error(&error.into()))
}

/// Takes the main window over: from here on it is watched, and `hidden` says
/// it starts in the tray.
pub(crate) fn attach(host: &Host, hidden: bool) {
    let _ = HOST.set(host.clone());
    let window = main_window();
    host.app()
        .sampler
        .send(Control::SetWindowProbe(Box::new(|| {
            sampling_state(main_window() as isize)
        })));
    if hidden {
        crate::sampler::begin_away(WindowState::Hidden);
        *AWAY.lock().unwrap() = Some((true, Some(Instant::now())));
        VIEW.store(WindowState::Hidden as u8, Ordering::Relaxed);
    } else {
        HAS_SHOWN.store(true, Ordering::Relaxed);
    }
    if window != 0 {
        x11::watch(window, follow);
    }
}

fn main_window() -> u32 {
    static WINDOW: AtomicU32 = AtomicU32::new(0);
    let known = WINDOW.load(Ordering::Relaxed);
    if known != 0 {
        return known;
    }
    let window = crate::platform::x_window_id();
    WINDOW.store(window, Ordering::Relaxed);
    window
}

fn window_state(window: u32) -> WindowState {
    if wayland::attached() {
        return wayland::state();
    }
    match x11::standing(window) {
        Some(standing) if !standing.shown && standing.away => WindowState::Hidden,
        Some(standing) if !standing.shown => WindowState::Minimized,
        _ => WindowState::Shown,
    }
}

/// The main window went out of sight or came back: the sampler and the
/// interface hear of it.
pub(crate) fn follow() {
    let next = window_state(main_window());
    if VIEW.swap(next as u8, Ordering::Relaxed) == next as u8 {
        return;
    }
    let Some(host) = HOST.get() else {
        return;
    };
    crate::memory_report::window(next);
    if next != WindowState::Shown {
        crate::sampler::begin_away(next);
        *AWAY.lock().unwrap() = Some((next == WindowState::Hidden, Some(Instant::now())));
        crate::memory_pressure::decommit_unused_heaps();
        return;
    }
    let away = AWAY.lock().unwrap().take();
    let background_interval_ms = crate::sampler::end_away();
    host.app().sampler.send(Control::Refresh);
    host.emit(HostEvent::Restored(RestoredInfo {
        from: if away.is_some_and(|(tray, _)| tray) {
            "tray".into()
        } else {
            "minimized".into()
        },
        away_ms: away
            .and_then(|(_, since)| since)
            .map_or(0, |since| since.elapsed().as_millis() as u64),
        background_interval_ms,
        first_show: Some(!HAS_SHOWN.swap(true, Ordering::Relaxed)),
        page_asked: PAGE_ASKED.swap(false, Ordering::Relaxed),
    }));
}

/// The state the sampler paces itself by: shown as long as any window with
/// readings is.
pub fn sampling_state(window: isize) -> WindowState {
    if FLYOUT.load(Ordering::Relaxed)
        || CARD.load(Ordering::Relaxed)
        || DESKTOP_MONITOR.load(Ordering::Relaxed)
    {
        return WindowState::Shown;
    }
    window_state(window as u32)
}

/// Shows the main window in front of the others.
pub fn show_main(host: &Host) {
    let window = main_window();
    if wayland::attached() {
        wayland::show(host);
    } else {
        x11::activate(window);
    }
    hotkey::retry_failed(host);
}

/// `show_main` for a page the caller opens: a return from the tray stays on
/// it, whatever page the settings open then.
pub fn show_main_at_page(host: &Host) {
    PAGE_ASKED.store(
        VIEW.load(Ordering::Relaxed) != WindowState::Shown as u8,
        Ordering::Relaxed,
    );
    show_main(host);
}

/// Takes the main window off the screen and the taskbar; without a tray icon
/// to bring it back it is only minimized.
pub fn hide_main(window: &NativeWindow) {
    let host = window.app_handle();
    if wayland::attached() {
        wayland::hide(host, !tray_available());
    } else {
        hide(main_window());
    }
    hotkey::resume_if_suspended(host);
}

/// Takes the main window off the screen before the last writes of a quit.
pub(crate) fn hide_to_quit(host: &Host) {
    if VIEW.load(Ordering::Relaxed) != WindowState::Shown as u8 {
        return;
    }
    // Its place is not to be told any more once it is hidden.
    crate::window_state::flush();
    if wayland::attached() {
        wayland::hide(host, false);
    } else {
        x11::hide(main_window());
    }
}

/// Sampling goes on while the display is off: there is nothing to keep up.
pub(crate) fn sync_history_power() {}

fn hide(window: u32) {
    if tray_available() {
        x11::hide(window);
    } else {
        x11::minimize(window);
    }
}

/// The hotkey and a click on the tray icon: hides the window when it is the
/// one in use, or else shows it in front.
pub(crate) fn toggle_main(host: &Host) {
    if wayland::attached() {
        wayland::toggle(host, !tray_available());
        return;
    }
    let window = main_window();
    if x11::standing(window).is_some_and(|standing| standing.shown && standing.active) {
        hide(window);
        hotkey::resume_if_suspended(host);
    } else {
        show_main(host);
    }
}

pub fn build_tray(host: &Host) -> std::io::Result<()> {
    tray::start(host)
}

/// Whether a tray icon is there to bring the window back.
pub(crate) fn tray_available() -> bool {
    tray::available()
}

pub fn set_tray_reading(snapshot: &argus_core::Snapshot) {
    tray::reading(snapshot);
}

pub fn set_tray_update(_host: &Host, version: Option<&str>) {
    tray::badge(version.is_some());
}

/// Updates come from where Argus was installed from, so none is announced.
pub fn notify_update(_title: &str, _text: &str) {}

pub fn apply_language(_host: &Host) {
    tray::language();
}

pub fn apply_theme(host: &Host, theme: Theme) {
    host.emit(HostEvent::ThemeChanged { dark: dark(theme) });
}

pub fn apply_tray(settings: &Settings) {
    tray::apply(settings);
}

pub fn apply_taskbar_monitor(_host: &Host, _monitor: &TaskbarMonitor) {}

pub fn apply_thresholds(thresholds: &Thresholds) {
    tray::limits(thresholds);
}

pub fn dark(theme: Theme) -> bool {
    crate::platform::is_dark(theme)
}

pub fn animations_enabled() -> bool {
    crate::platform::system_motion()
}

/// The delay of a test instance that tries the tray, which others leave out.
pub fn test_tray_delay() -> Option<Duration> {
    if !testing() {
        return None;
    }
    let millis = std::env::var("ARGUS_TEST_TRAY_DELAY_MS")
        .ok()?
        .parse::<u64>()
        .ok()?;
    (1..=10_000)
        .contains(&millis)
        .then(|| Duration::from_millis(millis))
}

/// The pointer; far from every window while X11 does not know where it is.
pub fn cursor() -> [i32; 2] {
    x11::pointer().map_or([i32::MIN / 4; 2], |(x, y)| [x, y])
}

pub fn shutdown(_host: &Host) {
    tray::close();
}

pub fn set_card_open(open: bool) {
    CARD.store(open, Ordering::Relaxed);
}

pub fn flyout_open() -> bool {
    FLYOUT.load(Ordering::Relaxed)
}

pub fn set_flyout_open(open: bool) {
    FLYOUT.store(open, Ordering::Relaxed);
}

pub fn set_desktop_monitor_shown(shown: bool) {
    DESKTOP_MONITOR.store(shown, Ordering::Relaxed);
}

pub fn desk_hovered() -> Option<(String, Anchor)> {
    let placed = desk::hovered()?;
    Some((placed.reading.clone(), beside(&placed)?))
}

pub fn desk_spot(reading: &str) -> Option<Anchor> {
    beside(&desk::spot(reading)?)
}

pub fn desk_monitor_rect() -> Option<[i32; 4]> {
    desk::shown_rect()
}

/// A card's place beside a group of the desktop monitor.
fn beside(placed: &desk::Placed) -> Option<Anchor> {
    let screen = desk::screen_at(placed.part[0], placed.part[1])?;
    Some(Anchor {
        icon: placed.part,
        work: screen.work,
        monitor: screen.rect,
        scale: desk::scale(),
        overflow: None,
        aside: Some(placed.window),
    })
}

pub fn mark_right_press() {}

/// A right click on the tray opens the desktop's own menu, not a panel.
pub fn right_press() -> Option<Instant> {
    None
}

/// Where a test's flyout opens: the top right of the primary display.
pub fn sample_anchor() -> Anchor {
    let (monitor, work) = x11::screens()
        .into_iter()
        .next()
        .map_or(([0, 0, 1920, 1080], [0, 0, 1920, 1080]), |screen| {
            (screen.rect, screen.work)
        });
    Anchor {
        icon: [work[2] - 160, work[1] - 24, work[2] - 136, work[1]],
        work,
        monitor,
        scale: 1.,
        overflow: None,
        aside: None,
    }
}

pub fn tray_hover(host: &Host, rest: bool) {
    host.emit(HostEvent::TrayCard {
        open: rest,
        anchor: rest.then(sample_anchor),
    });
}

pub(crate) fn window_title(window: &gpui_kit::gpui::Window) -> String {
    match crate::platform::window_id(window) {
        // Wayland tells no program its own title.
        0 => app_title(),
        id => x11::title(id).unwrap_or_default(),
    }
}
