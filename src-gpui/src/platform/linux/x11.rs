//! Windows, displays and the pointer through X11 (and so XWayland): what
//! GPUI's window does not offer, or offers only on the interface thread.
//! One connection serves the process, from any thread. Without a display
//! every call does nothing and every question has no answer.

use std::sync::OnceLock;

use x11rb::connection::Connection as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, MapState,
    StackMode, Window as WindowId,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _GTK_WORKAREAS_D0,
        _MOTIF_WM_HINTS,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST,
        _NET_MOVERESIZE_WINDOW,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_BELOW,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_STICKY,
        _NET_WM_USER_TIME,
        _NET_WM_WINDOW_OPACITY,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WORKAREA,
        WM_CHANGE_STATE,
        WM_STATE,
    }
}

struct Server {
    conn: RustConnection,
    root: WindowId,
    atoms: Atoms,
}

/// Left, top, right, bottom, in root coordinates.
pub(crate) type Rect = [i32; 4];

fn server() -> Option<&'static Server> {
    static SERVER: OnceLock<Option<Server>> = OnceLock::new();
    SERVER
        .get_or_init(|| {
            std::env::var_os("DISPLAY")?;
            let connect = || -> Result<Server, Box<dyn std::error::Error>> {
                let (conn, screen) = x11rb::connect(None)?;
                let root = conn.setup().roots[screen].root;
                let atoms = Atoms::new(&conn)?.reply()?;
                Ok(Server { conn, root, atoms })
            };
            connect()
                .inspect_err(|_| log::warn!("x11: no connection to the display"))
                .ok()
        })
        .as_ref()
}

/// The connection, for questions about the keyboard.
pub(crate) fn connection() -> Option<&'static RustConnection> {
    server().map(|server| &server.conn)
}

impl Server {
    /// Sends what was asked for, and drops the errors and events that came:
    /// a window that is gone is no failure here, and nothing else reads them.
    fn flush(&self) {
        let _ = self.conn.flush();
        while let Ok(Some(_)) = self.conn.poll_for_event() {}
    }

    /// A request to the window manager.
    fn ask(&self, window: WindowId, kind: u32, data: [u32; 5]) {
        let event = ClientMessageEvent::new(32, window, kind, data);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = self.conn.send_event(false, self.root, mask, event);
    }

    fn numbers(&self, window: WindowId, property: u32) -> Option<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 4096)
            .ok()?
            .reply()
            .ok()?;
        reply.value32().map(Iterator::collect)
    }

    fn states(&self, window: WindowId) -> Vec<u32> {
        self.numbers(window, self.atoms._NET_WM_STATE)
            .unwrap_or_default()
    }

    /// Adds (`on`) or removes up to two states.
    fn set_states(&self, window: WindowId, on: bool, first: u32, second: u32) {
        self.ask(
            window,
            self.atoms._NET_WM_STATE,
            [u32::from(on), first, second, 1, 0],
        );
    }

    /// The window's area without its frame.
    fn client(&self, window: WindowId) -> Option<Rect> {
        let size = self.conn.get_geometry(window).ok()?.reply().ok()?;
        let at = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let (x, y) = (i32::from(at.dst_x), i32::from(at.dst_y));
        Some([x, y, x + i32::from(size.width), y + i32::from(size.height)])
    }

    fn mapped(&self, window: WindowId) -> bool {
        self.conn
            .get_window_attributes(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|attributes| attributes.map_state != MapState::UNMAPPED)
    }
}

/// How the main window stands on the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Standing {
    /// Neither minimized nor hidden.
    pub shown: bool,
    /// It is the window in use.
    pub active: bool,
    /// Hidden from the taskbar as well (`hide`).
    pub away: bool,
}

pub(crate) fn standing(window: WindowId) -> Option<Standing> {
    let server = server()?;
    let states = server.states(window);
    let active = server
        .numbers(server.root, server.atoms._NET_ACTIVE_WINDOW)
        .is_some_and(|active| active.first() == Some(&window));
    Some(Standing {
        shown: server.mapped(window) && !states.contains(&server.atoms._NET_WM_STATE_HIDDEN),
        active,
        // Or it has not been shown yet: no window manager knows it.
        away: states.contains(&server.atoms._NET_WM_STATE_SKIP_TASKBAR)
            || server
                .numbers(window, server.atoms.WM_STATE)
                .is_none_or(|state| state.is_empty()),
    })
}

/// Shows the window in front of the others, back on the taskbar if it was
/// hidden from it.
pub(crate) fn activate(window: WindowId) {
    let Some(server) = server() else {
        return;
    };
    let atoms = &server.atoms;
    if server
        .states(window)
        .contains(&atoms._NET_WM_STATE_SKIP_TASKBAR)
    {
        server.set_states(
            window,
            false,
            atoms._NET_WM_STATE_SKIP_TASKBAR,
            atoms._NET_WM_STATE_SKIP_PAGER,
        );
    }
    let _ = server.conn.map_window(window);
    // As a pager (2): the user asked for it, by the hotkey or the tray, and
    // window managers refuse an application's own request without a time.
    server.ask(window, atoms._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    server.flush();
}

pub(crate) fn minimize(window: WindowId) {
    if let Some(server) = server() {
        const ICONIC: u32 = 3;
        server.ask(window, server.atoms.WM_CHANGE_STATE, [ICONIC, 0, 0, 0, 0]);
        server.flush();
    }
}

/// Minimizes the window and takes it off the taskbar.
pub(crate) fn hide(window: WindowId) {
    if let Some(server) = server() {
        // In this order: Mutter does not minimize a window that is already
        // off the taskbar.
        minimize(window);
        server.set_states(
            window,
            true,
            server.atoms._NET_WM_STATE_SKIP_TASKBAR,
            server.atoms._NET_WM_STATE_SKIP_PAGER,
        );
        server.flush();
    }
}

/// Makes a pop-up that is not shown yet a window of the desktop's: under the
/// others, without a frame, on every workspace, and in no taskbar or window
/// list. Mutter and KWin keep the pop-ups they leave alone above everything.
pub(crate) fn rest_beneath(window: WindowId) {
    use x11rb::properties::{WmHints, WmSizeHints, WmSizeHintsSpecification};
    use x11rb::protocol::xproto::{ChangeWindowAttributesAux, PropMode};
    let Some(server) = server().filter(|server| !server.mapped(window)) else {
        return;
    };
    let (conn, atoms) = (&server.conn, &server.atoms);
    let aux = ChangeWindowAttributesAux::new().override_redirect(0);
    let _ = conn.change_window_attributes(window, &aux);
    let lists = [
        (
            atoms._NET_WM_WINDOW_TYPE,
            &[atoms._NET_WM_WINDOW_TYPE_UTILITY][..],
        ),
        (
            atoms._NET_WM_STATE,
            &[
                atoms._NET_WM_STATE_BELOW,
                atoms._NET_WM_STATE_SKIP_TASKBAR,
                atoms._NET_WM_STATE_SKIP_PAGER,
                atoms._NET_WM_STATE_STICKY,
            ],
        ),
    ];
    for (property, values) in lists {
        let _ = conn.change_property32(PropMode::REPLACE, window, property, AtomEnum::ATOM, values);
    }
    // Every desktop.
    let _ = conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms._NET_WM_DESKTOP,
        AtomEnum::CARDINAL,
        &[u32::MAX],
    );
    // Only the decorations are named, and there are none.
    let _ = conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms._MOTIF_WM_HINTS,
        atoms._MOTIF_WM_HINTS,
        &[2, 0, 0, 0, 0],
    );
    // It takes no keyboard, so showing it takes none from another window.
    let hints = WmHints {
        input: Some(false),
        ..WmHints::new()
    };
    let _ = hints.set(conn, window);
    let size = WmSizeHints {
        position: Some((WmSizeHintsSpecification::UserSpecified, 0, 0)),
        ..WmSizeHints::new()
    };
    let _ = size.set_normal_hints(conn, window);
}

/// The window's area without its frame, and whether it is maximized; none
/// while it is not shown.
pub(crate) fn placement(window: WindowId) -> Option<(Rect, bool)> {
    let server = server()?;
    if !standing(window)?.shown {
        return None;
    }
    let maximized = server
        .states(window)
        .contains(&server.atoms._NET_WM_STATE_MAXIMIZED_VERT);
    Some((server.client(window)?, maximized))
}

/// Puts a managed window back where `placement` found it.
pub(crate) fn restore(window: WindowId, [left, top, right, bottom]: Rect, maximized: bool) {
    let Some(server) = server() else {
        return;
    };
    if right <= left || bottom <= top {
        return;
    }
    // Static gravity (10): the position is the window's own, not its
    // frame's. All four values are given (0xf00), by an application (0x1000).
    server.ask(
        window,
        server.atoms._NET_MOVERESIZE_WINDOW,
        [
            10 | 0xf00 | 0x1000,
            left as u32,
            top as u32,
            (right - left) as u32,
            (bottom - top) as u32,
        ],
    );
    if maximized {
        server.set_states(
            window,
            true,
            server.atoms._NET_WM_STATE_MAXIMIZED_VERT,
            server.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
        );
    }
    server.flush();
}

/// Where a window the window manager leaves alone (a pop-up) goes among the
/// others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Above,
    Below,
}

/// Shows a window that has not been shown yet, without activating it.
pub(crate) fn show_inactive(window: WindowId) {
    if let Some(server) = server() {
        let _ = server.conn.change_property32(
            x11rb::protocol::xproto::PropMode::REPLACE,
            window,
            server.atoms._NET_WM_USER_TIME,
            AtomEnum::CARDINAL,
            &[0],
        );
        let _ = server.conn.map_window(window);
        server.flush();
    }
}

/// Places and shows a pop-up, without activating it.
pub(crate) fn place(
    window: WindowId,
    (x, y): (i32, i32),
    (width, height): (i32, i32),
    level: Level,
) {
    let Some(server) = server() else {
        return;
    };
    let aux = ConfigureWindowAux::new()
        .x(x)
        .y(y)
        .width(width.max(1) as u32)
        .height(height.max(1) as u32)
        .stack_mode(match level {
            Level::Above => StackMode::ABOVE,
            Level::Below => StackMode::BELOW,
        });
    let _ = server.conn.configure_window(window, &aux);
    let _ = server.conn.map_window(window);
    server.flush();
}

pub(crate) fn move_to(window: WindowId, x: i32, y: i32) {
    if let Some(server) = server() {
        let aux = ConfigureWindowAux::new().x(x).y(y);
        let _ = server.conn.configure_window(window, &aux);
        server.flush();
    }
}

pub(crate) fn unmap(window: WindowId) {
    if let Some(server) = server() {
        let _ = server.conn.unmap_window(window);
        server.flush();
    }
}

/// Calls `changed` whenever the window is minimized, hidden, shown or
/// activated, from a thread of its own with its own connection.
pub(crate) fn watch(window: WindowId, changed: impl Fn() + Send + 'static) {
    use x11rb::protocol::xproto::ChangeWindowAttributesAux;
    let spawned = std::thread::Builder::new()
        .name("argus-window".into())
        .spawn(move || {
            let Ok((conn, _)) = x11rb::connect(None) else {
                return;
            };
            let events = EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY;
            let aux = ChangeWindowAttributesAux::new().event_mask(events);
            let _ = conn.change_window_attributes(window, &aux);
            let _ = conn.flush();
            while let Ok(event) = conn.wait_for_event() {
                use x11rb::protocol::Event;
                match event {
                    Event::DestroyNotify(gone) if gone.window == window => return,
                    Event::PropertyNotify(_) | Event::MapNotify(_) | Event::UnmapNotify(_) => {
                        changed();
                    }
                    _ => {}
                }
            }
        });
    if spawned.is_err() {
        log::warn!("x11: the window is not watched");
    }
}

/// The area of a pop-up that is shown.
pub(crate) fn area(window: WindowId) -> Option<Rect> {
    let server = server()?;
    server
        .mapped(window)
        .then(|| server.client(window))
        .flatten()
}

/// How opaque the window is, 0 to 1.
pub(crate) fn set_opacity(window: WindowId, opacity: f32) {
    if let Some(server) = server() {
        let property = server.atoms._NET_WM_WINDOW_OPACITY;
        if opacity >= 1. {
            let _ = server.conn.delete_property(window, property);
        } else {
            let value = (f64::from(opacity.max(0.)) * f64::from(u32::MAX)) as u32;
            let _ = server.conn.change_property32(
                x11rb::protocol::xproto::PropMode::REPLACE,
                window,
                property,
                AtomEnum::CARDINAL,
                &[value],
            );
        }
        server.flush();
    }
}

/// Whether clicks pass through the window to what lies behind it.
pub(crate) fn set_click_through(window: WindowId, through: bool) {
    if let Some(server) = server() {
        let _ = if through {
            server.conn.shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                x11rb::protocol::xproto::ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            )
        } else {
            server
                .conn
                .shape_mask(shape::SO::SET, shape::SK::INPUT, window, 0, 0, x11rb::NONE)
        };
        server.flush();
    }
}

/// Where the pointer is, as far as X11 knows: over a Wayland window it stays
/// where it last was on one of XWayland's.
pub(crate) fn pointer() -> Option<(i32, i32)> {
    let server = server()?;
    let reply = server.conn.query_pointer(server.root).ok()?.reply().ok()?;
    Some((i32::from(reply.root_x), i32::from(reply.root_y)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Screen {
    pub name: String,
    pub primary: bool,
    pub rect: Rect,
    /// Its area without panels and docks.
    pub work: Rect,
}

fn overlap(a: Rect, b: Rect) -> Rect {
    [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ]
}

fn filled(rect: Rect) -> bool {
    rect[2] > rect[0] && rect[3] > rect[1]
}

/// The work area of the display at `rect`: the largest part any of `areas`
/// (left, top, width, height one after another) leaves of it.
fn work_of(rect: Rect, areas: &[u32]) -> Rect {
    areas
        .as_chunks::<4>()
        .0
        .iter()
        .map(|area| {
            let [x, y, width, height] = area.map(|n| n as i32);
            overlap(rect, [x, y, x + width, y + height])
        })
        .filter(|work| filled(*work))
        .max_by_key(|work| i64::from(work[2] - work[0]) * i64::from(work[3] - work[1]))
        .unwrap_or(rect)
}

/// The displays, the primary one first.
pub(crate) fn screens() -> Vec<Screen> {
    let Some(server) = server() else {
        return Vec::new();
    };
    let Some(reply) = server
        .conn
        .randr_get_monitors(server.root, true)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return Vec::new();
    };
    // Mutter tells each display's own work area; the standard property one
    // rectangle for the whole desktop, a first workspace's first.
    let areas = server
        .numbers(server.root, server.atoms._GTK_WORKAREAS_D0)
        .filter(|areas| areas.len() >= 4)
        .or_else(|| {
            let mut areas = server.numbers(server.root, server.atoms._NET_WORKAREA)?;
            areas.truncate(4);
            Some(areas)
        })
        .unwrap_or_default();
    let mut screens: Vec<Screen> = reply
        .monitors
        .iter()
        .map(|monitor| {
            let (x, y) = (i32::from(monitor.x), i32::from(monitor.y));
            let rect = [
                x,
                y,
                x + i32::from(monitor.width),
                y + i32::from(monitor.height),
            ];
            let name = server
                .conn
                .get_atom_name(monitor.name)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
                .unwrap_or_default();
            Screen {
                name,
                primary: monitor.primary,
                rect,
                work: work_of(rect, &areas),
            }
        })
        .collect();
    screens.sort_by_key(|screen| !screen.primary);
    screens
}

/// The title a window shows.
pub(crate) fn title(window: WindowId) -> Option<String> {
    let server = server()?;
    let reply = server
        .conn
        .get_property(
            false,
            window,
            server.atoms._NET_WM_NAME,
            AtomEnum::ANY,
            0,
            1024,
        )
        .ok()?
        .reply()
        .ok()?;
    Some(String::from_utf8_lossy(&reply.value).into_owned())
}

#[cfg(test)]
mod tests {
    use super::work_of;

    #[test]
    fn a_display_takes_the_work_area_that_lies_on_it() {
        let left = [0, 0, 1920, 1080];
        let right = [1920, 0, 4480, 1440];
        // Each display's own: a panel above the first, none on the second.
        let areas = [0, 32, 1920, 1048, 1920, 0, 2560, 1440];
        assert_eq!(work_of(left, &areas), [0, 32, 1920, 1080]);
        assert_eq!(work_of(right, &areas), right);
        // One for the whole desktop.
        assert_eq!(work_of(left, &[0, 32, 4480, 1408]), [0, 32, 1920, 1080]);
        // None, or one that misses the display, takes nothing off it.
        assert_eq!(work_of(left, &[]), left);
        assert_eq!(work_of(left, &[5000, 0, 100, 100]), left);
    }
}
