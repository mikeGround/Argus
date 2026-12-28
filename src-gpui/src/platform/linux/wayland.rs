//! The main window in a Wayland session. No other thread and no X11 number
//! reaches it there: what the tray, the shortcut or a second start ask for is
//! done on the interface's thread, through GPUI. Hidden, the window is
//! unmapped; the compositor chooses its place when it comes back.

use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::gpui::{AnyWindowHandle, AsyncApp, Entity, WindowBounds, WindowVisibility};
use gpui_kit::{App, AppContext as _, Window};

use crate::native_runtime::Host;
use crate::sampler::WindowState;

/// How long a token the desktop gave may be used.
const TOKEN_LIFE: Duration = Duration::from_secs(5);
/// How long the window stays away when it is shown anew to come to the front:
/// long enough for the compositor's last word on the old one to arrive.
const RETURN: Duration = Duration::from_millis(60);

/// The main window is one of Wayland's.
static ATTACHED: AtomicBool = AtomicBool::new(false);
static MAPPED: AtomicBool = AtomicBool::new(false);
/// The compositor shows none of it: minimized, or on another workspace.
static SUSPENDED: AtomicBool = AtomicBool::new(false);
/// Away for a moment only (`RETURN`), which is no absence to tell of.
static RETURNING: AtomicBool = AtomicBool::new(false);
/// The size to return to, and whether the window is maximized.
static SIZE: Mutex<Option<([i32; 2], bool)>> = Mutex::new(None);
static TOKEN: Mutex<Option<(String, Instant)>> = Mutex::new(None);

thread_local! {
    static MAIN: RefCell<Option<(AnyWindowHandle, AsyncApp)>> = const { RefCell::new(None) };
}

/// Holds the subscriptions, which last as long as it does.
struct Follower;

pub(crate) fn attached() -> bool {
    ATTACHED.load(Ordering::Relaxed)
}

pub(crate) fn state() -> WindowState {
    if !MAPPED.load(Ordering::Relaxed) {
        WindowState::Hidden
    } else if SUSPENDED.load(Ordering::Relaxed) {
        WindowState::Minimized
    } else {
        WindowState::Shown
    }
}

pub(crate) fn size() -> Option<([i32; 2], bool)> {
    *SIZE.lock().unwrap()
}

/// Takes the main window over. `hidden`: it has not been shown yet.
pub(crate) fn attach(window: &mut Window, hidden: bool, cx: &mut App) {
    ATTACHED.store(true, Ordering::Relaxed);
    MAPPED.store(!hidden, Ordering::Relaxed);
    let follower: Entity<Follower> = cx.new(|cx| {
        cx.observe_window_bounds(window, |_, window, _| note_size(window))
            .detach();
        cx.observe_window_visibility(window, |_, visibility, _, _| {
            if !RETURNING.load(Ordering::Relaxed) {
                SUSPENDED.store(visibility == WindowVisibility::Hidden, Ordering::Relaxed);
                crate::shell::follow();
            }
        })
        .detach();
        Follower
    });
    // The window lives as long as Argus does.
    std::mem::forget(follower);
    note_size(window);
    MAIN.set(Some((window.window_handle(), cx.to_async())));
}

fn note_size(window: &Window) {
    if !MAPPED.load(Ordering::Relaxed) {
        return;
    }
    let bounds = window.window_bounds();
    let maximized = !matches!(bounds, WindowBounds::Windowed(_));
    let size = bounds.get_bounds().size;
    *SIZE.lock().unwrap() = Some((
        [f32::from(size.width) as i32, f32::from(size.height) as i32],
        maximized,
    ));
}

/// Keeps a token for the window's next return.
pub(crate) fn note_token(token: String) {
    if !token.is_empty() {
        *TOKEN.lock().unwrap() = Some((token, Instant::now()));
    }
}

fn token() -> Option<String> {
    let (token, since) = TOKEN.lock().unwrap().take()?;
    (since.elapsed() < TOKEN_LIFE).then_some(token)
}

/// Runs `act` on the main window, on the interface's thread.
fn with_window(host: &Host, act: impl FnOnce(&mut Window, &mut App) + Send + 'static) {
    let _ = host.run_on_main_thread(move || {
        let Some((handle, app)) = MAIN.with_borrow(Clone::clone) else {
            return;
        };
        // The interface may be at work on the window right now.
        app.spawn(async move |cx| {
            let _ = handle.update(cx, |_, window, cx| act(window, cx));
        })
        .detach();
    });
}

/// Shows the window in front of the others.
pub(crate) fn show(host: &Host) {
    with_window(host, bring);
}

fn bring(window: &mut Window, cx: &mut App) {
    let token = token();
    if MAPPED.load(Ordering::Relaxed) {
        if let Some(token) = token {
            window.activate_with_token(&token);
        } else if !window.is_window_active() {
            // Without a token the compositor would only announce that the
            // window is ready. One that opens comes to the front.
            RETURNING.store(true, Ordering::Relaxed);
            window.unmap();
            let handle = window.window_handle();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(RETURN).await;
                let _ = handle.update(cx, |_, window, _| {
                    RETURNING.store(false, Ordering::Relaxed);
                    // Not if it was hidden meanwhile.
                    if MAPPED.load(Ordering::Relaxed) {
                        map(window);
                    }
                });
            })
            .detach();
        }
        return;
    }
    map(window);
    if let Some(token) = token {
        window.activate_with_token(&token);
    }
}

fn map(window: &mut Window) {
    if let Err(error) = window.map() {
        // Its text may name the hardware.
        log::warn!("the window could not be shown again");
        log::debug!("{error:#}");
        return;
    }
    MAPPED.store(true, Ordering::Relaxed);
    SUSPENDED.store(false, Ordering::Relaxed);
    crate::shell::follow();
}

/// Takes the window off the screen, or only minimizes it.
pub(crate) fn hide(host: &Host, minimize: bool) {
    with_window(host, move |window, _| put_away(window, minimize));
}

fn put_away(window: &mut Window, minimize: bool) {
    if minimize {
        window.minimize_window();
    } else if MAPPED.swap(false, Ordering::Relaxed) {
        window.unmap();
        crate::shell::follow();
    }
}

/// Hides the window when it is the one in use, or else shows it in front.
pub(crate) fn toggle(host: &Host, minimize: bool) {
    let owner = host.clone();
    with_window(host, move |window, cx| {
        if state() == WindowState::Shown && window.is_window_active() {
            put_away(window, minimize);
            crate::shell::hotkey::resume_if_suspended(&owner);
        } else {
            bring(window, cx);
            crate::shell::hotkey::retry_failed(&owner);
        }
    });
}
