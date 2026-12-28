//! Pop-ups of a Wayland session through XWayland. No Wayland window may
//! choose its place, which the desktop monitor and its cards need. They are
//! drawn on an X11 connection of their own, on the same loop, with a graphics
//! device of their own: the one made for Wayland surfaces takes no others. The
//! connection is made for the first pop-up and closed after the last.

use std::cell::RefCell;
use std::rc::Rc;

use calloop::LoopHandle;
use gpui::{
    AnyWindowHandle, CursorStyle, GraphicalEnvironment, PlatformWindow, WindowKind, WindowParams,
};

use super::{DisplayConnection, LinuxCommon, X11Connection};

#[derive(Default)]
pub(crate) struct Overlay {
    connection: RefCell<Option<X11Connection>>,
}

impl Overlay {
    /// The environment to open the window in, if it is one for the overlay.
    pub(crate) fn takes(
        connection: &DisplayConnection,
        params: &WindowParams,
    ) -> Option<GraphicalEnvironment> {
        if params.kind != WindowKind::PopUp || !matches!(connection, DisplayConnection::Wayland(_))
        {
            return None;
        }
        connection
            .graphical_environment()
            .filter(|environment| environment.x11_display.is_some())
    }

    pub(crate) fn open(
        &self,
        environment: &GraphicalEnvironment,
        loop_handle: &LoopHandle<'static, ()>,
        common: &Rc<RefCell<LinuxCommon>>,
        handle: AnyWindowHandle,
        params: WindowParams,
    ) -> anyhow::Result<Box<dyn PlatformWindow>> {
        if self.connection.borrow().is_none() {
            let connection =
                X11Connection::attach(loop_handle.clone(), common.clone(), environment)?;
            *self.connection.borrow_mut() = Some(connection);
        }
        let connection = self.connection.borrow();
        let connection = connection.as_ref().expect("connected above");
        connection.open_window(handle, params)
    }

    pub(crate) fn set_cursor_style(&self, style: CursorStyle) {
        if let Some(connection) = &*self.connection.borrow() {
            connection.set_cursor_style(style);
        }
    }

    /// Closes the connection once its last window is gone. Runs between
    /// iterations of the loop, when none of its sources is being dispatched.
    pub(crate) fn settle(&self) {
        let idle = self
            .connection
            .borrow()
            .as_ref()
            .is_some_and(|connection| !connection.has_windows());
        if idle {
            self.close();
        }
    }

    pub(crate) fn close(&self) {
        let connection = self.connection.borrow_mut().take();
        drop(connection);
    }
}
