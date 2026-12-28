//! Key combinations grabbed on the X server for the show/hide hotkey. A
//! connection and a thread of their own wait for them. This is for sessions of
//! X11's own: under Wayland they would be heard only while an XWayland window
//! has the keyboard, so there the desktop is asked instead (`portal`).

use std::sync::{Arc, Mutex, OnceLock};

use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask, Window};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

use super::keys;
use crate::hotkey::{ALT, Accelerator, CTRL, RegisterError, SHIFT, WIN};

/// There is no X server, or its keyboard has no such key (`EINVAL`).
const UNAVAILABLE: RegisterError = RegisterError::Os(22);

struct Grabs {
    conn: Arc<RustConnection>,
    root: Window,
    /// The combinations held: the hotkey's number, its key and modifiers.
    held: Mutex<Vec<(i32, u8, u16)>>,
}

fn grabs() -> Option<&'static Grabs> {
    static GRABS: OnceLock<Option<Grabs>> = OnceLock::new();
    GRABS
        .get_or_init(|| {
            std::env::var_os("DISPLAY")?;
            let (conn, screen) = x11rb::connect(None).ok()?;
            let root = conn.setup().roots[screen].root;
            let conn = Arc::new(conn);
            let events = conn.clone();
            std::thread::Builder::new()
                .name("argus-hotkey".into())
                .spawn(move || listen(&events))
                .ok()?;
            Some(Grabs {
                conn,
                root,
                held: Mutex::new(Vec::new()),
            })
        })
        .as_ref()
}

fn listen(conn: &RustConnection) {
    // Holding the key repeats it: a release and a press at the same time.
    let mut released = None;
    let mut down = false;
    while let Ok(event) = conn.wait_for_event() {
        match event {
            Event::KeyPress(key) => {
                let repeated = down || released == Some(key.time);
                down = true;
                let modifiers = u16::from(key.state) & MODIFIERS;
                let known = grabs().is_some_and(|grabs| {
                    let held = grabs.held.lock().unwrap();
                    held.iter()
                        .any(|(_, code, wanted)| (*code, *wanted) == (key.detail, modifiers))
                });
                if known
                    && !repeated
                    && let Some(host) = super::HOST.get()
                {
                    super::toggle_main(host);
                }
            }
            Event::KeyRelease(key) => {
                released = Some(key.time);
                down = false;
            }
            _ => {}
        }
    }
}

/// The modifiers a combination is told apart by; Caps Lock and Num Lock are
/// not among them.
const MODIFIERS: u16 = 0b100_1101;
const CAPS_LOCK: u16 = 1 << 1;
const NUM_LOCK: u16 = 1 << 4;

fn modifiers(a: &Accelerator) -> u16 {
    [
        (SHIFT, 1 << 0),
        (CTRL, 1 << 2),
        (ALT, 1 << 3),
        (WIN, 1 << 6),
    ]
    .into_iter()
    .filter(|(modifier, _)| a.modifiers() & modifier != 0)
    .fold(0, |mask, (_, bit)| mask | bit)
}

/// The combination with either lock on or off.
fn variants(modifiers: u16) -> [ModMask; 4] {
    [0, CAPS_LOCK, NUM_LOCK, CAPS_LOCK | NUM_LOCK].map(|lock| ModMask::from(modifiers | lock))
}

pub(super) fn register(a: &Accelerator) -> Result<(), RegisterError> {
    let grabs = grabs().ok_or(UNAVAILABLE)?;
    let mut held = grabs.held.lock().unwrap();
    if held.iter().any(|(id, ..)| *id == a.id()) {
        return Err(RegisterError::Taken);
    }
    let code = keys::keycode(&a.key().code).ok_or(UNAVAILABLE)?;
    let modifiers = modifiers(a);
    for mask in variants(modifiers) {
        let grabbed = grabs
            .conn
            .grab_key(
                false,
                grabs.root,
                mask,
                code,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(ReplyError::from)
            .and_then(|cookie| cookie.check());
        if let Err(error) = grabbed {
            release(grabs, code, modifiers);
            return Err(match error {
                ReplyError::X11Error(error) if error.error_kind == ErrorKind::Access => {
                    RegisterError::Taken
                }
                _ => UNAVAILABLE,
            });
        }
    }
    held.push((a.id(), code, modifiers));
    Ok(())
}

pub(super) fn unregister(a: &Accelerator) {
    let Some(grabs) = grabs() else {
        return;
    };
    let mut held = grabs.held.lock().unwrap();
    if let Some(index) = held.iter().position(|(id, ..)| *id == a.id()) {
        let (_, code, modifiers) = held.remove(index);
        release(grabs, code, modifiers);
    }
}

fn release(grabs: &Grabs, code: u8, modifiers: u16) {
    for mask in variants(modifiers) {
        let _ = grabs.conn.ungrab_key(code, grabs.root, mask);
    }
    let _ = grabs.conn.flush();
}
