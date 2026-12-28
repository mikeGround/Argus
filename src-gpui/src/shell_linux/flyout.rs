//! The window of the desktop monitor's cards: a pop-up placed through X11.
//! It never takes the keyboard, so nothing here activates it, and it goes
//! when the pointer leaves it and the monitor.

use super::WindowHandle;
use crate::platform::x11::{self, Level};

pub(crate) fn install(window: &gpui_kit::gpui::Window) -> WindowHandle {
    WindowHandle::of(window)
}

pub(crate) fn set_passive(_passive: bool) {}

pub(crate) fn set_alpha(window: WindowHandle, alpha: Option<u8>) {
    x11::set_opacity(
        window.id(),
        alpha.map_or(1., |alpha| f32::from(alpha) / 255.),
    );
}

pub(crate) fn place(window: WindowHandle, x: i32, y: i32, width: i32, height: i32) {
    x11::place(window.id(), (x, y), (width, height), Level::Above);
}

pub(crate) fn move_to(window: WindowHandle, x: i32, y: i32) {
    x11::move_to(window.id(), x, y);
}

pub(crate) fn activate(_window: WindowHandle) {}

pub(crate) fn dismiss_on_foreground(_pair: Option<(WindowHandle, isize)>) {}

pub(crate) fn hide(window: WindowHandle) {
    x11::unmap(window.id());
}

pub(crate) fn visible(window: WindowHandle) -> bool {
    x11::area(window.id()).is_some()
}

pub(crate) fn rect(window: WindowHandle) -> [i32; 4] {
    x11::area(window.id()).unwrap_or_default()
}
