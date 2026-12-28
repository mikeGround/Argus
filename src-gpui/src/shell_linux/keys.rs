//! The keys of the active keyboard layout, as the X server knows them, and
//! the names of their symbols. Recording a hotkey needs them.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// How long a layout is taken for the current one: labels are drawn with it.
const KEPT: Duration = Duration::from_secs(5);

/// The active layout; none without an X server.
fn keymap() -> Option<Arc<Keymap>> {
    static KNOWN: Mutex<Option<(Instant, Option<Arc<Keymap>>)>> = Mutex::new(None);
    let mut known = KNOWN.lock().unwrap();
    if let Some((at, keymap)) = &*known
        && at.elapsed() < KEPT
    {
        return keymap.clone();
    }
    let keymap = crate::platform::x11::connection()
        .and_then(Keymap::of)
        .map(Arc::new);
    *known = Some((Instant::now(), keymap.clone()));
    keymap
}

/// The X symbol of a key's stored name (`KeyA`, `ArrowUp`), and that symbol's
/// name for the keys not named by a character or a number.
fn named(code: &str) -> Option<(u32, &'static str)> {
    Some(match code {
        "Escape" => (0xff1b, "Escape"),
        "Enter" => (0xff0d, "Return"),
        "Space" => (0x20, "space"),
        "Tab" => (0xff09, "Tab"),
        "Backspace" => (0xff08, "BackSpace"),
        "Delete" => (0xffff, "Delete"),
        "Insert" => (0xff63, "Insert"),
        "Home" => (0xff50, "Home"),
        "End" => (0xff57, "End"),
        "PageUp" => (0xff55, "Prior"),
        "PageDown" => (0xff56, "Next"),
        "ArrowLeft" => (0xff51, "Left"),
        "ArrowUp" => (0xff52, "Up"),
        "ArrowRight" => (0xff53, "Right"),
        "ArrowDown" => (0xff54, "Down"),
        "CapsLock" => (0xffe5, "Caps_Lock"),
        "ScrollLock" => (0xff14, "Scroll_Lock"),
        "NumLock" => (0xff7f, "Num_Lock"),
        "Pause" => (0xff13, "Pause"),
        "PrintScreen" => (0xff61, "Print"),
        "ContextMenu" => (0xff67, "Menu"),
        "Semicolon" => (0x3b, "semicolon"),
        "Equal" => (0x3d, "equal"),
        "Comma" => (0x2c, "comma"),
        "Minus" => (0x2d, "minus"),
        "Period" => (0x2e, "period"),
        "Slash" => (0x2f, "slash"),
        "Backquote" => (0x60, "grave"),
        "BracketLeft" => (0x5b, "bracketleft"),
        "BracketRight" => (0x5d, "bracketright"),
        "Backslash" | "IntlBackslash" => (0x5c, "backslash"),
        "Quote" => (0x27, "apostrophe"),
        "NumpadAdd" => (0xffab, "KP_Add"),
        "NumpadSubtract" => (0xffad, "KP_Subtract"),
        "NumpadMultiply" => (0xffaa, "KP_Multiply"),
        "NumpadDivide" => (0xffaf, "KP_Divide"),
        "NumpadDecimal" => (0xffae, "KP_Decimal"),
        "NumpadEnter" => (0xff8d, "KP_Enter"),
        "AudioVolumeDown" => (0x1008_ff11, "XF86AudioLowerVolume"),
        "AudioVolumeMute" => (0x1008_ff12, "XF86AudioMute"),
        "AudioVolumeUp" => (0x1008_ff13, "XF86AudioRaiseVolume"),
        "MediaPlayPause" => (0x1008_ff14, "XF86AudioPlay"),
        "MediaStop" => (0x1008_ff15, "XF86AudioStop"),
        "MediaTrackPrevious" => (0x1008_ff16, "XF86AudioPrev"),
        "MediaTrackNext" => (0x1008_ff17, "XF86AudioNext"),
        _ => return None,
    })
}

fn keysym(code: &str) -> Option<u32> {
    if let Some((symbol, _)) = named(code) {
        return Some(symbol);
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

/// The name of the key's symbol: `a`, `F5`, `Prior`, `KP_1`.
pub(super) fn symbol_name(code: &str) -> Option<String> {
    if let Some((_, name)) = named(code) {
        return Some(name.into());
    }
    keysym(code)?;
    Some(if let Some(letter) = code.strip_prefix("Key") {
        letter.to_ascii_lowercase()
    } else if let Some(digit) = code.strip_prefix("Digit") {
        digit.into()
    } else if let Some(digit) = code.strip_prefix("Numpad") {
        format!("KP_{digit}")
    } else {
        code.into()
    })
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
pub(crate) fn typing<'a>(character: char, offered: &[&'a str]) -> Option<(&'a str, bool)> {
    typing_with(&*keymap()?, character, offered.iter().copied())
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

/// The number of the key in the active layout.
pub(super) fn keycode(code: &str) -> Option<u8> {
    Some(keymap()?.key(keysym(code)?)?.0)
}

/// What the key prints in the active layout.
pub(crate) fn printed(code: &str) -> Option<char> {
    let keymap = keymap()?;
    let keysym = keymap.plain(keymap.key(keysym(code)?)?.0)?;
    let character = match keysym {
        latin @ (0x21..=0x7e | 0xa1..=0xff) => char::from_u32(latin)?,
        unicode if unicode >> 24 == 1 => char::from_u32(unicode & 0x00ff_ffff)?,
        _ => return None,
    };
    character.to_uppercase().next()
}

#[cfg(test)]
mod tests {
    use super::{Keymap, keysym, symbol_name, typing_with};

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

    /// Every key the settings offer can be asked for.
    #[test]
    fn the_offered_keys_are_known() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../../resources/hotkey-table.json")).unwrap();
        let unknown: Vec<_> = table["keys"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|key| key["code"].as_str())
            .filter(|code| keysym(code).is_none() || symbol_name(code).is_none())
            .collect();
        assert!(unknown.is_empty(), "{unknown:?}");
    }
}
