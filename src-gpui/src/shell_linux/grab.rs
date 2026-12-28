//! Key combinations grabbed on the X server for the show/hide hotkey. A
//! connection and a thread of their own wait for them. Under Wayland they are
//! heard only while an X11 (XWayland) window has the keyboard.

use std::sync::{Arc, Mutex, OnceLock};

use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask, Window};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

use crate::hotkey::{ALT, Accelerator, CTRL, RegisterError, SHIFT, WIN};

/// There is no X server, or its keyboard has no such key (`EINVAL`).
const UNAVAILABLE: RegisterError = RegisterError::Os(22);

struct Grabs {
    conn: Arc<RustConnection>,
    root: Window,
    /// The combinations held: the hotkey's number, its key and modifiers.
    held: Mutex<Vec<(i32, u8, u16)>>,
    /// Asked for once per layout: labels are drawn with it.
    keymap: Mutex<Option<Arc<Keymap>>>,
}

impl Grabs {
    fn keymap(&self) -> Option<Arc<Keymap>> {
        let mut kept = self.keymap.lock().unwrap();
        if kept.is_none() {
            *kept = Keymap::of(&self.conn).map(Arc::new);
        }
        kept.clone()
    }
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
                keymap: Mutex::new(None),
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
            Event::MappingNotify(_) => {
                if let Some(grabs) = grabs() {
                    *grabs.keymap.lock().unwrap() = None;
                }
            }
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

/// The X keysym for a key's stored name (`KeyA`, `ArrowUp`).
fn keysym(code: &str) -> Option<u32> {
    let named = match code {
        "Escape" => 0xff1b,
        "Enter" => 0xff0d,
        "Space" => 0x20,
        "Tab" => 0xff09,
        "Backspace" => 0xff08,
        "Delete" => 0xffff,
        "Insert" => 0xff63,
        "Home" => 0xff50,
        "End" => 0xff57,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "CapsLock" => 0xffe5,
        "ScrollLock" => 0xff14,
        "NumLock" => 0xff7f,
        "Pause" => 0xff13,
        "PrintScreen" => 0xff61,
        "ContextMenu" => 0xff67,
        "Semicolon" => 0x3b,
        "Equal" => 0x3d,
        "Comma" => 0x2c,
        "Minus" => 0x2d,
        "Period" => 0x2e,
        "Slash" => 0x2f,
        "Backquote" => 0x60,
        "BracketLeft" => 0x5b,
        "BracketRight" => 0x5d,
        "Backslash" | "IntlBackslash" => 0x5c,
        "Quote" => 0x27,
        "NumpadAdd" => 0xffab,
        "NumpadSubtract" => 0xffad,
        "NumpadMultiply" => 0xffaa,
        "NumpadDivide" => 0xffaf,
        "NumpadDecimal" => 0xffae,
        "NumpadEnter" => 0xff8d,
        "AudioVolumeDown" => 0x1008_ff11,
        "AudioVolumeMute" => 0x1008_ff12,
        "AudioVolumeUp" => 0x1008_ff13,
        "MediaPlayPause" => 0x1008_ff14,
        "MediaStop" => 0x1008_ff15,
        "MediaTrackPrevious" => 0x1008_ff16,
        "MediaTrackNext" => 0x1008_ff17,
        _ => 0,
    };
    if named != 0 {
        return Some(named);
    }
    let single = |rest: &str| match rest.as_bytes() {
        [byte] => Some(u32::from(*byte)),
        _ => None,
    };
    if let Some(letter) = code.strip_prefix("Key") {
        return single(letter).map(|letter| letter + 0x20);
    }
    if let Some(digit) = code.strip_prefix("Digit") {
        return single(digit);
    }
    if let Some(digit) = code.strip_prefix("Numpad") {
        return single(digit).map(|digit| digit - 0x30 + 0xffb0);
    }
    let number: u32 = code.strip_prefix('F')?.parse().ok()?;
    (1..=24).contains(&number).then_some(0xffbd + number)
}

/// The symbols of the keyboard's keys in the active layout.
struct Keymap {
    first: u8,
    per_key: usize,
    keysyms: Vec<u32>,
}

impl Keymap {
    fn of(conn: &RustConnection) -> Option<Self> {
        let setup = conn.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let mapping = conn
            .get_keyboard_mapping(first, last - first + 1)
            .ok()?
            .reply()
            .ok()?;
        Some(Self {
            first,
            per_key: usize::from(mapping.keysyms_per_keycode).max(1),
            keysyms: mapping.keysyms,
        })
    }

    /// The key that gives `keysym`, and whether it does so with Shift only.
    fn key(&self, keysym: u32) -> Option<(u8, bool)> {
        let column = |column: usize| {
            let mut keys = self.keysyms.chunks(self.per_key);
            keys.position(|keysyms| keysyms.get(column) == Some(&keysym))
        };
        let (index, shifted) = match column(0) {
            Some(index) => (index, false),
            None => (column(1)?, true),
        };
        Some((self.first + index as u8, shifted))
    }

    /// What the key gives with nothing held.
    fn plain(&self, keycode: u8) -> Option<u32> {
        let index = usize::from(keycode.checked_sub(self.first)?);
        self.keysyms.get(index * self.per_key).copied()
    }
}

/// The symbol that types a character: Latin-1 as it is, others by code point.
/// The older symbols of some alphabets are not tried.
fn typed(character: char) -> u32 {
    match character as u32 {
        latin @ 0x20..=0xff => latin,
        other => 0x0100_0000 | other,
    }
}

/// Which of the offered keys types `character` in the active layout, and
/// whether with Shift.
pub(crate) fn typing<'a>(
    character: char,
    offered: impl Iterator<Item = &'a str>,
) -> Option<(&'a str, bool)> {
    typing_with(&*grabs()?.keymap()?, character, offered)
}

fn typing_with<'a>(
    keymap: &Keymap,
    character: char,
    mut offered: impl Iterator<Item = &'a str>,
) -> Option<(&'a str, bool)> {
    let (keycode, shifted) = keymap.key(typed(character))?;
    let code = offered.find(|code| {
        !code.starts_with("Numpad")
            && keysym(code)
                .and_then(|keysym| keymap.key(keysym))
                .map(|key| key.0)
                == Some(keycode)
    })?;
    Some((code, shifted))
}

/// What the key prints in the active layout.
pub(crate) fn printed(code: &str) -> Option<char> {
    let keymap = grabs()?.keymap()?;
    let keysym = keymap.plain(keymap.key(keysym(code)?)?.0)?;
    let character = match keysym {
        latin @ (0x21..=0x7e | 0xa1..=0xff) => char::from_u32(latin)?,
        unicode if unicode >> 24 == 1 => char::from_u32(unicode & 0x00ff_ffff)?,
        _ => return None,
    };
    character.to_uppercase().next()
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
    let code = keysym(&a.key().code)
        .and_then(|keysym| Some(grabs.keymap()?.key(keysym)?.0))
        .ok_or(UNAVAILABLE)?;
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

#[cfg(test)]
mod tests {
    use super::{Keymap, keysym, typing_with};

    #[test]
    fn a_character_is_traced_to_its_key() {
        // Two symbols a key: `a A`, `1 !`, the numeric pad's 1, `ż Ż`.
        let keymap = Keymap {
            first: 8,
            per_key: 2,
            keysyms: vec![0x61, 0x41, 0x31, 0x21, 0xffb1, 0, 0x0100_017c, 0x0100_017b],
        };
        let offered = ["Numpad1", "KeyA", "Digit1"];
        let find = |character| typing_with(&keymap, character, offered.into_iter());
        assert_eq!(find('a'), Some(("KeyA", false)));
        assert_eq!(find('A'), Some(("KeyA", true)));
        assert_eq!(find('!'), Some(("Digit1", true)));
        assert_eq!(find('ż'), None);
        assert_eq!(find('?'), None);
        assert_eq!(keymap.plain(9), Some(0x31));
        assert_eq!(keymap.plain(7), None);
    }

    #[test]
    fn keys_have_their_x11_symbols() {
        for (code, symbol) in [
            ("KeyA", 0x61),
            ("Digit5", 0x35),
            ("Numpad3", 0xffb3),
            ("F1", 0xffbe),
            ("F12", 0xffc9),
            ("ArrowUp", 0xff52),
        ] {
            assert_eq!(keysym(code), Some(symbol), "{code}");
        }
        assert_eq!(keysym("F99"), None);
        assert_eq!(keysym("KeyAB"), None);
    }

    /// Every key the settings offer can be grabbed.
    #[test]
    fn the_offered_keys_are_known() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../../resources/hotkey-table.json")).unwrap();
        let unknown: Vec<_> = table["keys"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|key| key["code"].as_str())
            .filter(|code| keysym(code).is_none())
            .collect();
        assert!(unknown.is_empty(), "{unknown:?}");
    }
}
