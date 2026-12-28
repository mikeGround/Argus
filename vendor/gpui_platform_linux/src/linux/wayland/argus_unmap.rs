//! Taking a window off the screen and putting it back. Unmapped, an
//! `xdg_toplevel` is as good as new: the compositor forgets its title, limits
//! and state, and it takes no buffer before a new first configure.

use super::*;

/// What the compositor is told again when the window comes back.
#[derive(Default)]
pub(super) struct Told {
    pub(super) title: Option<String>,
    pub(super) min_size: Option<Size<Pixels>>,
    /// The window has no place on the screen, and nothing may be drawn to it.
    pub(super) unmapped: bool,
    /// Its swapchain was given up.
    released: bool,
}

impl Told {
    pub(super) fn new(params: &WindowParams) -> Self {
        Self {
            title: None,
            min_size: params.window_min_size,
            unmapped: !params.show,
            released: false,
        }
    }
}

impl WaylandWindowStatePtr {
    pub(super) fn is_unmapped(&self) -> bool {
        self.state.borrow().told.unmapped
    }

    pub(super) fn unmap(&self) {
        let mut state = self.state.borrow_mut();
        if state.told.unmapped || state.surface_state.toplevel().is_none() {
            return;
        }
        state.told.unmapped = true;
        self.frame_loop.set(FrameLoop::Unconfigured);
        state.pending_frame_callback = None;
        state.in_progress_configure = None;
        state.resize_throttle = false;
        // Before the surface loses its buffer: no frame still on its way may
        // give it another.
        if let Some(renderer) = &mut state.renderer {
            renderer.unconfigure_surface();
            state.told.released = true;
        }
        state.surface.attach(None, 0, 0);
        state.surface.commit();
        state.visibility = WindowVisibility::Hidden;
        // GPUI may be borrowed here, as the caller is one of its windows.
        let this = self.clone();
        state
            .globals
            .executor
            .spawn(async move {
                if this.is_unmapped() {
                    this.report_visibility(WindowVisibility::Hidden);
                }
            })
            .detach();
    }

    pub(super) fn map(&self) -> anyhow::Result<()> {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        if !state.told.unmapped {
            return Ok(());
        }
        if state.told.released {
            state.replace_surface()?;
            state.told.released = false;
        }
        if let Some(toplevel) = state.surface_state.toplevel() {
            if let Some(title) = &state.told.title {
                toplevel.set_title(title.clone());
            }
            if let Some(app_id) = &state.app_id {
                toplevel.set_app_id(app_id.clone());
            }
            if let Some(size) = state.told.min_size {
                toplevel.set_min_size(f32::from(size.width) as i32, f32::from(size.height) as i32);
            }
            if state.maximized {
                toplevel.set_maximized();
            }
            if state.fullscreen {
                toplevel.set_fullscreen(None);
            }
        }
        if let Some(decoration) = state.surface_state.decoration() {
            decoration.set_mode(state.decorations.to_xdg());
        }
        state.told.unmapped = false;
        state.redraw_requested = true;
        // Without a buffer, this asks for the first configure.
        state.surface.commit();
        Ok(())
    }
}

impl WaylandWindowState {
    fn replace_surface(&mut self) -> anyhow::Result<()> {
        let client = self.client.get_client();
        let context = client.borrow().gpu_context.clone();
        let context = context.borrow();
        let context = context
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no GPU context"))?;
        let window = RawWindow {
            window: self.surface.id().as_ptr().cast::<c_void>(),
            display: self
                .surface
                .backend()
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("the Wayland connection is gone"))?
                .display_ptr()
                .cast::<c_void>(),
        };
        let config = WgpuSurfaceConfig {
            size: self.bounds.to_device_pixels(self.scale).size,
            transparent: self.is_transparent(),
            preferred_present_mode: None,
        };
        let Some(renderer) = &mut self.renderer else {
            return Ok(());
        };
        renderer.replace_surface(&window, config, &context.instance)
    }
}

impl WaylandWindow {
    /// Raises the window with a token the desktop gave for a click elsewhere
    /// (the tray, a shortcut, a second start).
    pub(super) fn activate_with(&self, token: &str) {
        let state = self.borrow();
        if let Some(activation) = &state.globals.activation {
            activation.activate(token.to_owned(), &state.surface);
        }
    }
}
