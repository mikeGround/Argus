//! The displays the desktop spans, as the settings name them; a test
//! instance may name displays of its own (`set_test`).

use std::sync::Mutex;

use crate::platform::x11;

/// A display of the desktop.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Display {
    /// The connector it is on (`DP-1`), the same after a restart.
    pub key: String,
    pub name: String,
    pub primary: bool,
    pub rect: [i32; 4],
    #[serde(skip)]
    pub monitor: isize,
}

impl Display {
    pub fn width(&self) -> i32 {
        self.rect[2] - self.rect[0]
    }

    pub fn height(&self) -> i32 {
        self.rect[3] - self.rect[1]
    }
}

static TEST: Mutex<Option<Vec<Display>>> = Mutex::new(None);

/// The displays, the primary one first.
pub fn displays() -> Vec<Display> {
    if let Some(test) = TEST.lock().unwrap().clone() {
        return test;
    }
    x11::screens()
        .into_iter()
        .map(|screen| Display {
            key: screen.name.clone(),
            name: screen.name,
            primary: screen.primary,
            rect: screen.rect,
            monitor: 0,
        })
        .collect()
}

pub fn set_test(list: Option<Vec<Display>>) {
    *TEST.lock().unwrap() = list;
}
