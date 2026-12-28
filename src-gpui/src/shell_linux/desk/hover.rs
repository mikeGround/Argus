//! What the pointer rests on in the desktop monitor: once it has rested on a
//! group of readings, the card of that group's device is asked for
//! (`DesktopMonitorEvent::Rest`), and after that moving on to another group
//! asks for that one's at once, until the pointer leaves the window or a
//! button goes down on it.

use std::sync::Mutex;
use std::time::Duration;

use super::WindowHandle;
use crate::native_runtime::DesktopMonitorEvent;
use crate::platform::x11;

/// How long the pointer stays on a group before its card opens.
const REST: Duration = Duration::from_millis(400);

/// A group of readings in the monitor's window: its first reading's key, as
/// saved, and where it lies in the window, physical pixels.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Spot {
    pub reading: String,
    pub rect: [i32; 4],
}

/// A group on screen: its first reading's key, and where the group and the
/// monitor are, physical pixels.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Placed {
    pub reading: String,
    pub part: [i32; 4],
    pub window: [i32; 4],
}

struct State {
    window: Option<WindowHandle>,
    spots: Vec<Spot>,
    /// The group under the pointer, by its first reading.
    under: Option<String>,
    /// Counts the groups the pointer came to: a wait for an earlier one ends.
    turn: u64,
    /// The pointer has rested on a group since it came over the window.
    resting: bool,
    hovered: Option<Placed>,
    /// A card was asked for since the last press, which sends it away.
    card: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    window: None,
    spots: Vec::new(),
    under: None,
    turn: 0,
    resting: false,
    hovered: None,
    card: false,
});

impl State {
    fn at(&self, [x, y]: [i32; 2]) -> Option<&Spot> {
        self.spots.iter().find(|spot| {
            let [left, top, right, bottom] = spot.rect;
            (left..right).contains(&x) && (top..bottom).contains(&y)
        })
    }

    fn away(&mut self) {
        self.turn += 1;
        self.under = None;
        self.resting = false;
        self.hovered = None;
    }

    fn placed(&self, reading: &str) -> Option<Placed> {
        let window = x11::area(self.window?.id())?;
        let spot = self.spots.iter().find(|spot| spot.reading == reading)?;
        let [left, top, right, bottom] = spot.rect;
        Some(Placed {
            reading: spot.reading.clone(),
            part: [
                window[0] + left,
                window[1] + top,
                window[0] + right,
                window[1] + bottom,
            ],
            window,
        })
    }

    /// Notes what the pointer rests on; whether its card is to be asked for.
    fn rest(&mut self) -> bool {
        let Some(reading) = self.under.clone() else {
            return false;
        };
        self.hovered = self.placed(&reading);
        self.resting = self.hovered.is_some();
        self.card |= self.resting;
        self.resting
    }
}

pub(super) fn installed(window: WindowHandle) {
    let mut state = STATE.lock().unwrap();
    state.away();
    state.spots.clear();
    state.window = Some(window);
}

/// The pointer is over the window at `point`, physical pixels.
pub(crate) fn over(point: [i32; 2]) {
    let mut state = STATE.lock().unwrap();
    let under = state.at(point).map(|spot| spot.reading.clone());
    if under == state.under {
        return;
    }
    state.turn += 1;
    state.under = under;
    if state.under.is_none() {
        return;
    }
    if state.resting {
        let ask = state.rest();
        drop(state);
        if ask {
            super::emit(DesktopMonitorEvent::Rest);
        }
        return;
    }
    let turn = state.turn;
    drop(state);
    let _ = std::thread::Builder::new()
        .name("argus-rest".into())
        .spawn(move || {
            std::thread::sleep(REST);
            let ask = {
                let mut state = STATE.lock().unwrap();
                state.turn == turn && state.rest()
            };
            if ask {
                super::emit(DesktopMonitorEvent::Rest);
            }
        });
}

/// The pointer left the window. A card it opened stays while the pointer goes
/// over to it.
pub(crate) fn left() {
    STATE.lock().unwrap().away();
}

/// A button went down on the window: the card goes, and the pointer has to
/// rest again for another.
pub(super) fn pressed() {
    let card = {
        let mut state = STATE.lock().unwrap();
        state.away();
        std::mem::take(&mut state.card)
    };
    if card {
        super::emit(DesktopMonitorEvent::Press);
    }
}

pub(crate) fn hovered() -> Option<Placed> {
    STATE.lock().unwrap().hovered.clone()
}

/// Where the group whose first reading is `reading` is on screen.
pub(crate) fn spot(reading: &str) -> Option<Placed> {
    STATE.lock().unwrap().placed(reading)
}

pub(crate) fn shown_rect() -> Option<[i32; 4]> {
    let window = STATE.lock().unwrap().window?;
    x11::area(window.id())
}

pub(crate) fn set_spots(spots: Vec<Spot>) {
    STATE.lock().unwrap().spots = spots;
}

pub(crate) fn spot_count() -> usize {
    STATE.lock().unwrap().spots.len()
}
