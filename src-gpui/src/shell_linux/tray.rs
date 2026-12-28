//! The tray icon on Linux: a StatusNotifierItem on the session bus with its
//! menu (`com.canonical.dbusmenu`), drawn as on Windows (`tray_icon`). A
//! desktop shows it when it has a watcher for such items: KDE does, GNOME
//! with the AppIndicator extension. Without one there is no icon, and closing
//! the window exits Argus (`available`).

mod menu;
#[path = "../shell/tray/reading.rs"]
mod reading;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use smol::channel::{Receiver, Sender};
use smol::future::FutureExt as _;
use smol::stream::StreamExt as _;

use super::tray_icon::{self, Look, RECENT, Rect, Spec, VisualKey};
use crate::native_runtime::Host;
use crate::settings::{Settings, Thresholds, TrayIcon, TrayMetric};
use reading::{Meter, Sample};

const ITEM: &str = "/StatusNotifierItem";
const MENU: &str = "/MenuBar";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
/// The sizes the icon is offered at: panels at 100 % and at 200 %.
const SIZES: [u32; 2] = [24, 48];
/// The least a frame of the runner is held. Each goes over the bus and is
/// drawn by the desktop's shell, so the pace stays below that on Windows.
const LEAST_FRAME: Duration = Duration::from_millis(125);

/// Width, height, and ARGB pixels in network byte order.
type Pixmap = (i32, i32, Vec<u8>);

enum Message {
    Reading(Sample),
    Style {
        shown: bool,
        icon: TrayIcon,
        metric: TrayMetric,
    },
    Limits(Thresholds),
    Badge(bool),
    Language,
    Close,
}

/// What the bus objects answer with.
struct Shown {
    visible: bool,
    pixmaps: Vec<Pixmap>,
    tooltip: String,
}

type Board = Arc<Mutex<Shown>>;

static WORKER: Mutex<Option<Sender<Message>>> = Mutex::new(None);
/// A watcher took the icon, and the settings show it.
static AVAILABLE: AtomicBool = AtomicBool::new(false);

pub(super) fn available() -> bool {
    AVAILABLE.load(Ordering::Relaxed)
}

fn send(message: Message) {
    if let Some(worker) = &*WORKER.lock().unwrap() {
        let _ = worker.try_send(message);
    }
}

pub(super) fn start(host: &Host) -> std::io::Result<()> {
    let mut worker = WORKER.lock().unwrap();
    if worker.is_some() {
        return Ok(());
    }
    let (sender, messages) = smol::channel::unbounded();
    let task = host.clone();
    std::thread::Builder::new()
        .name("argus-tray".into())
        .spawn(move || {
            if let Err(error) = smol::block_on(run(task, messages)) {
                log::warn!("tray: {}", kind(&error));
            }
            AVAILABLE.store(false, Ordering::Relaxed);
        })?;
    *worker = Some(sender);
    drop(worker);
    let settings = host.settings().get();
    apply(&settings);
    limits(&settings.thresholds);
    Ok(())
}

pub(super) fn reading(snapshot: &argus_core::Snapshot) {
    if WORKER.lock().unwrap().is_some() {
        send(Message::Reading(Sample::from(snapshot)));
    }
}

pub(super) fn apply(settings: &Settings) {
    send(Message::Style {
        shown: settings.tray_visible,
        icon: settings.tray_icon,
        metric: settings.tray_metric,
    });
}

pub(super) fn limits(thresholds: &Thresholds) {
    send(Message::Limits(thresholds.clone()));
}

pub(super) fn badge(on: bool) {
    send(Message::Badge(on));
}

pub(super) fn language() {
    send(Message::Language);
}

pub(super) fn close() {
    send(Message::Close);
    *WORKER.lock().unwrap() = None;
}

/// What went wrong with the bus, without the message of whoever answered.
fn kind(error: &zbus::Error) -> &'static str {
    match error {
        zbus::Error::InputOutput(_) | zbus::Error::Address(_) => "no session bus",
        zbus::Error::MethodError(..) => "the watcher refused the icon",
        zbus::Error::NameTaken => "the name is taken",
        _ => "the session bus failed",
    }
}

struct Icon {
    look: TrayIcon,
    meter: Meter,
    recent: [Option<u8>; RECENT],
    load: Option<u8>,
    level: u8,
    frame: u8,
    badge: bool,
    drawn: Option<(TrayIcon, Option<VisualKey>, bool)>,
}

impl Icon {
    fn new() -> Self {
        Self {
            look: TrayIcon::default(),
            meter: Meter::default(),
            recent: [None; RECENT],
            load: None,
            level: 0,
            frame: 0,
            badge: false,
            drawn: None,
        }
    }

    fn read(&mut self) {
        let (load, level) = self.meter.reading(Instant::now());
        self.load = load;
        self.level = level;
        self.recent.rotate_left(1);
        self.recent[RECENT - 1] = load;
    }

    fn spec(&self) -> Option<Spec> {
        let look = match self.look {
            TrayIcon::Logo => return None,
            TrayIcon::Load => Look::Load,
            TrayIcon::Share => Look::Share,
            TrayIcon::Number => Look::Number,
            TrayIcon::Runner => Look::Runner,
        };
        Some(Spec {
            look,
            load: self.load,
            recent: self.recent,
            level: self.level,
            memory: self.meter.latest.memory(),
            frame: self.frame,
            light: light_panel(),
            badge: self.badge,
        })
    }

    /// The icon anew, if it looks different from the one last drawn.
    fn draw(&mut self) -> Option<Vec<Pixmap>> {
        let spec = self.spec();
        let key = (
            self.look,
            spec.map(|spec| tray_icon::visual_key(spec, SIZES[1])),
            self.badge,
        );
        if self.drawn.as_ref() == Some(&key) {
            return None;
        }
        self.drawn = Some(key);
        Some(match spec {
            Some(spec) => SIZES
                .iter()
                .map(|&size| {
                    let pixels =
                        tray_icon::render(spec, size, &|text, rect, _| figure(text, rect, size));
                    pixmap(size, &pixels)
                })
                .collect(),
            None => logo(),
        })
    }

    /// How long the runner holds a frame; none for the looks that stand.
    fn pace(&self, visible: bool) -> Option<Duration> {
        if self.look != TrayIcon::Runner || !visible {
            return None;
        }
        let rate = (f32::from(self.load.unwrap_or(0).min(100)) / 5.).max(1.);
        Some(Duration::from_millis((500. / rate).round() as u64).max(LEAST_FRAME))
    }
}

/// Whether the panel is light. GNOME's is dark in either appearance.
fn light_panel() -> bool {
    static GNOME: OnceLock<bool> = OnceLock::new();
    let gnome = *GNOME.get_or_init(|| {
        std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| desktop.contains("GNOME"))
    });
    !gnome && !crate::platform::system_dark_now()
}

fn pixmap(size: u32, rgba: &[u8]) -> Pixmap {
    let argb = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[red, green, blue, alpha]| [alpha, red, green, blue])
        .collect();
    (size as i32, size as i32, argb)
}

fn logo() -> Vec<Pixmap> {
    static LOGO: OnceLock<Vec<Pixmap>> = OnceLock::new();
    LOGO.get_or_init(|| {
        let bytes = include_bytes!("../../../resources/icons/32x32.png");
        image::load_from_memory(bytes)
            .map(|image| {
                let image = image.into_rgba8();
                vec![pixmap(image.width(), image.as_raw())]
            })
            .unwrap_or_default()
    })
    .clone()
}

/// The digits, five rows of three dots each, the leftmost the highest bit.
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 2, 2, 2],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];

/// The figure `text` in dots of whole pixels, as large as fits into `rect`
/// and in its middle: its coverage of an icon `size` wide.
fn figure(text: &str, rect: Rect, size: u32) -> Option<Vec<u8>> {
    let digits: Vec<_> = text
        .chars()
        .map(|c| c.to_digit(10).map(|digit| DIGITS[digit as usize]))
        .collect::<Option<_>>()?;
    let columns = (digits.len() as i32 * 4 - 1).max(1);
    let [left, top, right, bottom] = rect.map(|edge| edge.floor() as i32);
    let dot = ((right - left) / columns).min((bottom - top) / 5);
    if dot < 1 {
        return None;
    }
    let x = left + (right - left - columns * dot) / 2;
    let y = top + (bottom - top - 5 * dot) / 2;
    let side = size as i32;
    let mut coverage = vec![0; (size * size) as usize];
    for (index, digit) in digits.iter().enumerate() {
        for row in 0..5 * dot {
            for column in 0..3 * dot {
                let lit = digit[(row / dot) as usize] >> (2 - column / dot) & 1 == 1;
                let (px, py) = (x + index as i32 * 4 * dot + column, y + row);
                if lit && (0..side).contains(&px) && (0..side).contains(&py) {
                    coverage[(py * side + px) as usize] = 255;
                }
            }
        }
    }
    Some(coverage)
}

struct Item {
    host: Host,
    board: Board,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "SystemServices"
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.host.config().identifier.clone()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        super::app_title()
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        status(self.board.lock().unwrap().visible)
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> zbus::zvariant::OwnedObjectPath {
        zbus::zvariant::ObjectPath::from_static_str_unchecked(MENU).into()
    }

    // No `IconName`: hosts look an empty one up in the theme and show
    // nothing, and take the pixels only without it.
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        self.board.lock().unwrap().pixmaps.clone()
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
        let text = self.board.lock().unwrap().tooltip.clone();
        let (title, body) = text.split_once('\n').unwrap_or((&text, ""));
        (String::new(), Vec::new(), title.into(), body.into())
    }

    /// Comes right before a click is passed on, on Wayland.
    fn provide_xdg_activation_token(&self, token: String) {
        crate::platform::wayland::note_token(token);
    }

    fn activate(&self, _x: i32, _y: i32) {
        super::toggle_main(&self.host);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        super::show_main(&self.host);
    }

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        status: &str,
    ) -> zbus::Result<()>;
}

fn status(visible: bool) -> &'static str {
    if visible { "Active" } else { "Passive" }
}

/// Offers the icon to the desktop's watcher; whether there is one and it has
/// somewhere to show icons.
async fn register(connection: &zbus::Connection) -> bool {
    let name = connection
        .unique_name()
        .map(ToString::to_string)
        .unwrap_or_default();
    // KDE's daemon has served the watcher at either path.
    for path in ["/StatusNotifierWatcher", "/org/kde/StatusNotifierWatcher"] {
        // GNOME's extension takes the item's path, others its bus name; the
        // path is what an item elsewhere than the usual place sends.
        for service in [ITEM, name.as_str()] {
            let registered = connection
                .call_method(
                    Some(WATCHER),
                    path,
                    Some(WATCHER),
                    "RegisterStatusNotifierItem",
                    &service,
                )
                .await;
            if registered.is_ok() {
                return true;
            }
        }
    }
    false
}

enum Event {
    Message(Message),
    /// The watcher came (true) or went.
    Watcher(bool),
    Frame,
    Gone,
}

async fn run(host: Host, messages: Receiver<Message>) -> zbus::Result<()> {
    let board: Board = Arc::new(Mutex::new(Shown {
        visible: host.settings().get().tray_visible,
        pixmaps: logo(),
        tooltip: super::app_title(),
    }));
    let menu = menu::Menu::new(host.clone(), board.clone());
    let connection = zbus::connection::Builder::session()?
        .serve_at(
            ITEM,
            Item {
                host,
                board: board.clone(),
            },
        )?
        .serve_at(MENU, menu)?
        .build()
        .await?;
    let bus = zbus::fdo::DBusProxy::new(&connection).await?;
    let mut owners = bus
        .receive_name_owner_changed_with_args(&[(0, WATCHER)])
        .await?;
    let emitter = zbus::object_server::SignalEmitter::new(&connection, ITEM)?;
    let mut registered = register(&connection).await;
    log::info!("tray: icon registered={registered}");
    let mut icon = Icon::new();
    loop {
        let visible = board.lock().unwrap().visible;
        AVAILABLE.store(registered && visible, Ordering::Relaxed);
        let pace = icon.pace(registered && visible);
        let message = async { messages.recv().await.map_or(Event::Gone, Event::Message) };
        let watcher = async {
            match owners.next().await {
                Some(change) => {
                    Event::Watcher(change.args().is_ok_and(|args| args.new_owner().is_some()))
                }
                None => Event::Gone,
            }
        };
        let frame = async {
            match pace {
                Some(pace) => {
                    smol::Timer::after(pace).await;
                    Event::Frame
                }
                None => std::future::pending().await,
            }
        };
        // The runner's frame first: messages that keep coming hold it up
        // by no more than their own handling.
        match frame.or(message).or(watcher).await {
            Event::Gone | Event::Message(Message::Close) => return Ok(()),
            Event::Watcher(there) => registered = there && register(&connection).await,
            Event::Frame => icon.frame = (icon.frame + 1) % tray_icon::FRAMES as u8,
            Event::Message(Message::Reading(sample)) => {
                icon.meter.latest = sample;
                icon.read();
                tell(&board, sample.title(), &emitter).await?;
            }
            Event::Message(Message::Style {
                shown,
                icon: look,
                metric,
            }) => {
                icon.look = look;
                if icon.meter.select(metric) {
                    icon.recent = [None; RECENT];
                    icon.read();
                }
                if shown != visible {
                    board.lock().unwrap().visible = shown;
                    Item::new_status(&emitter, status(shown)).await?;
                }
            }
            Event::Message(Message::Limits(limits)) => icon.meter.limits = limits,
            Event::Message(Message::Badge(on)) => icon.badge = on,
            Event::Message(Message::Language) => {
                tell(&board, icon.meter.latest.title(), &emitter).await?;
                menu::Menu::changed(&connection).await?;
            }
        }
        if let Some(pixmaps) = icon.draw() {
            board.lock().unwrap().pixmaps = pixmaps;
            Item::new_icon(&emitter).await?;
        }
    }
}

/// Puts the readings into the tooltip, if they read differently.
async fn tell(
    board: &Board,
    text: String,
    emitter: &zbus::object_server::SignalEmitter<'_>,
) -> zbus::Result<()> {
    {
        let mut shown = board.lock().unwrap();
        if shown.tooltip == text {
            return Ok(());
        }
        shown.tooltip = text;
    }
    Item::new_tool_tip(emitter).await
}

#[cfg(test)]
mod icon_tests {
    use super::{Icon, LEAST_FRAME, TrayIcon, figure, logo, pixmap};

    #[test]
    fn pixels_go_out_alpha_first() {
        assert_eq!(pixmap(1, &[1, 2, 3, 4]).2, [4, 1, 2, 3]);
    }

    #[test]
    fn the_logo_is_square_and_whole() {
        let logo = logo();
        let (width, height, pixels) = &logo[0];
        assert_eq!(width, height);
        assert_eq!(pixels.len(), (width * height * 4) as usize);
    }

    #[test]
    fn figures_fit_and_are_centred() {
        for text in ["7", "42", "100"] {
            let coverage = figure(text, [0., 0., 24., 18.], 24).unwrap();
            assert!(coverage.contains(&255), "{text}");
            assert!(coverage[18 * 24..].iter().all(|c| *c == 0), "{text}");
        }
        assert!(figure("100", [0., 0., 8., 8.], 24).is_none());
        assert!(figure("x", [0., 0., 24., 18.], 24).is_none());
    }

    #[test]
    fn the_icon_is_drawn_again_only_when_it_changes() {
        let mut icon = Icon::new();
        icon.look = TrayIcon::Share;
        assert!(icon.draw().is_some());
        assert!(icon.draw().is_none());
        icon.look = TrayIcon::Logo;
        assert!(icon.draw().is_some());
    }

    #[test]
    fn only_a_shown_runner_moves() {
        let mut icon = Icon::new();
        assert_eq!(icon.pace(true), None);
        icon.look = TrayIcon::Runner;
        assert_eq!(icon.pace(false), None);
        icon.load = Some(100);
        assert_eq!(icon.pace(true), Some(LEAST_FRAME));
    }
}
