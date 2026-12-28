//! The title row's end: the window's caption buttons at the size Windows
//! gives its own, 46 × 32 px and flush with the window's top-right corner,
//! and before them the button that keeps the window above other windows.
//!
//! Minimize, maximize and close are native caption areas
//! (`WindowControlArea`): Windows hit-tests them as its own buttons, so the
//! maximize button keeps its snap layouts flyout, and their clicks go
//! through the platform window rather than through GPUI. Keeping on top is
//! an ordinary control of the client area.
use super::*;
use gpui_kit::component::{ActiveTheme, GlobalState, Icon, IconName, Sizable};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};

/// A press on a drag area that may become a window move (Linux): set on
/// mouse-down, consumed by the first move with the button held, cleared on
/// release.
#[cfg(target_os = "linux")]
static DRAG_PENDING: AtomicBool = AtomicBool::new(false);

/// A caption button, as Windows draws its own.
const BUTTON_WIDTH: f32 = 46.;
const BUTTON_HEIGHT: f32 = 32.;
/// The preference that keeps the main window above other windows.
pub(super) const KEEP_ON_TOP: &str = "alwaysOnTop";
/// The keep-on-top button, and its test anchor.
pub(super) const KEEP_ON_TOP_BUTTON: &str = "caption-on-top";

impl Desktop {
    /// Whether the main window stays above other windows.
    pub(super) fn keeps_on_top(&self) -> bool {
        self.prefs.get(KEEP_ON_TOP, false)
    }

    /// Keeps the main window above other windows, or returns it to the
    /// normal level. Test instances keep their place at the bottom of the
    /// desktop: above every window, one would cover the desktop in use.
    pub(super) fn keep_on_top(&mut self, on: bool) {
        self.prefs.set(KEEP_ON_TOP, on);
        if !self.options.test {
            crate::platform::keep_on_top(&self.host, on);
        }
    }

    /// The title row: `content` drags the window, and so does the room
    /// under the caption buttons.
    pub(super) fn title_row(
        &self,
        content: impl IntoElement,
        height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id("title-bar")
            .h(height)
            .flex_shrink_0()
            .flex()
            .flex_row()
            // A press here moves the window; it never starts a text
            // selection. A press on the caption arrives through the hit
            // test, and the move loop swallows its release, so a selection
            // started by it would follow the pointer afterwards.
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                GlobalState::suppress_text_selection(cx)
            })
            .child(
                div()
                    .h_full()
                    .w_0()
                    .flex_grow(1.)
                    .min_w_0()
                    .child(content)
                    .drags_window(),
            )
            .child(
                div()
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    // Keep the glyphs above the same dim that covers the page
                    // and the transparent space between the caption buttons.
                    .child(deferred(self.caption_buttons(window, cx)))
                    .child(div().w_full().flex_grow(1.).drags_window()),
            )
    }

    /// Keep on top, minimize, maximize (restore while maximized) and close.
    /// Their colours are the component library's caption roles: the
    /// secondary fill, and Windows red under a white glyph for close.
    fn caption_buttons(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let ink = theme.foreground;
        let plain = (
            theme.secondary_hover,
            theme.secondary_active,
            theme.secondary_foreground,
        );
        let close = (theme.danger, theme.danger_active, theme.danger_foreground);
        let button = move |id: &'static str, (hover, press, hover_ink): (Hsla, Hsla, Hsla)| {
            div()
                .id(id)
                .relative()
                .flex_shrink_0()
                .w(px(BUTTON_WIDTH))
                .h(px(BUTTON_HEIGHT))
                .flex()
                .items_center()
                .justify_center()
                .text_color(ink)
                .hover(move |s| s.bg(hover).text_color(hover_ink))
                .active(move |s| s.bg(press).text_color(hover_ink))
        };
        // On Windows the system answers a press on a caption area itself;
        // GPUI's other platforms ignore those areas, so a click acts here.
        #[cfg(not(windows))]
        let host = self.host.clone();
        let native = move |id, area, glyph: IconName, colors| {
            let control = button(id, colors)
                .window_control_area(area)
                .child(Icon::new(glyph).small());
            #[cfg(not(windows))]
            let control = {
                let host = host.clone();
                control
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, _| match area {
                        WindowControlArea::Min => window.minimize_window(),
                        WindowControlArea::Max => window.zoom_window(),
                        WindowControlArea::Close => close_main_window(&host, window),
                        _ => {}
                    })
            };
            control
        };
        let on_top = self.keeps_on_top();
        let control: SharedString = KEEP_ON_TOP_BUTTON.into();
        let title = label(if on_top {
            "shell.window.onTopOff"
        } else {
            "shell.window.onTop"
        });
        let p = self.nav.palette;
        let keep = button(KEEP_ON_TOP_BUTTON, plain)
            .role(Role::Button)
            .aria_label(label("shell.window.onTop"))
            .aria_toggled(if on_top {
                Toggled::True
            } else {
                Toggled::False
            })
            .tooltip(move |window, cx| widgets::tooltip(title.clone(), window, cx))
            // Kept on top, the pin is filled with the accent.
            .child(self.moving_icon(
                &control,
                if on_top { "PinFilledIcon" } else { "PinIcon" },
                Some(if on_top { p.accent } else { ink }),
                Some(px(14.)),
            ))
            .child(self.icon_probe(&control))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.act(
                    FrontendAction::Preference(KEEP_ON_TOP.into(), json!(!on_top)),
                    window,
                    cx,
                )
            }));
        div()
            .flex()
            .h(px(BUTTON_HEIGHT))
            .child(keep)
            .child(native(
                "minimize",
                WindowControlArea::Min,
                IconName::WindowMinimize,
                plain,
            ))
            .child(if window.is_maximized() {
                native(
                    "restore",
                    WindowControlArea::Max,
                    IconName::WindowRestore,
                    plain,
                )
            } else {
                native(
                    "maximize",
                    WindowControlArea::Max,
                    IconName::WindowMaximize,
                    plain,
                )
            })
            .child(native(
                "close",
                WindowControlArea::Close,
                IconName::WindowClose,
                close,
            ))
    }
}

/// The caption's close button outside Windows: what the system's close
/// asks of the main window (`platform::attach_window`). With close to tray
/// on, the window goes out of sight and the tray icon or the hotkey brings
/// it back; otherwise Argus exits, as the tray's Exit does (and Windows'
/// `WM_CLOSE`), so open monitor windows don't keep it running.
#[cfg(not(windows))]
fn close_main_window(host: &crate::native_runtime::Host, window: &mut Window) {
    if host.settings().get().close_to_tray {
        log::info!("caption close hidden to background (minimized)");
        window.minimize_window();
    } else {
        log::info!("caption close exits Argus");
        host.exit(0);
    }
}

/// An area of the window's own title that moves the window.
pub(super) trait DragsWindow: Sized {
    fn drags_window(self) -> Self;
}

impl DragsWindow for Div {
    /// On Windows the system's hit test answers `WindowControlArea::Drag`
    /// (moving, snapping and maximizing on a double click); GPUI's Linux
    /// windows ignore it. There a press that moves hands the window to the
    /// compositor (X11 `_NET_WM_MOVERESIZE`, Wayland `xdg_toplevel.move`),
    /// and a double click maximizes or restores it, as on Windows. Moving on
    /// the first motion rather than on the press keeps the double click.
    fn drags_window(self) -> Self {
        let area = self.window_control_area(WindowControlArea::Drag);
        #[cfg(target_os = "linux")]
        let area = area
            .on_mouse_down(MouseButton::Left, |event, window, _| {
                let double = event.click_count >= 2;
                DRAG_PENDING.store(!double, Ordering::Relaxed);
                if double {
                    window.zoom_window();
                }
            })
            .on_mouse_move(|event: &MouseMoveEvent, window, cx| {
                if event.pressed_button == Some(MouseButton::Left)
                    && DRAG_PENDING.swap(false, Ordering::Relaxed)
                {
                    window.start_window_move();
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(MouseButton::Left, |_, _, _| {
                DRAG_PENDING.store(false, Ordering::Relaxed)
            })
            .on_mouse_up_out(MouseButton::Left, |_, _, _| {
                DRAG_PENDING.store(false, Ordering::Relaxed)
            });
        area
    }
}
