//! The window manager animates its windows itself. The interface's own fades
//! only read the preference here.

use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(true);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(_handle: Option<isize>, enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}
