//! The show/hide hotkey through the desktop's GlobalShortcuts portal, which
//! GNOME and KDE offer on Wayland and which hears the keys whatever window
//! has the keyboard. The desktop asks the user once about each combination
//! and remembers the answer; it may also be given other keys in the
//! desktop's own settings.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use smol::channel::{Receiver, Sender};
use smol::future::FutureExt as _;
use smol::stream::StreamExt as _;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::keys;
use crate::hotkey::{ALT, Accelerator, CTRL, RegisterError, SHIFT, WIN};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
/// How long a change waits for the next one, as when one combination takes
/// the place of another.
const SETTLE: Duration = Duration::from_millis(80);
/// `ENOSYS`: the desktop has no such portal, or it failed.
const UNAVAILABLE: u32 = 38;
/// `ECANCELED`: the user or the desktop turned the combination down.
pub(super) const REFUSED: u32 = 125;

/// The combinations asked for; the last one counts. There are two only while
/// one takes the place of the other.
static WANTED: Mutex<Vec<Accelerator>> = Mutex::new(Vec::new());
static WORKER: Mutex<Option<Sender<()>>> = Mutex::new(None);

/// Asks the desktop for the combination. What comes of it arrives later:
/// `super::hotkey::refused` hears when there is none.
pub(super) fn register(a: &Accelerator) -> Result<(), RegisterError> {
    if trigger(a).is_none() {
        return Err(RegisterError::Os(UNAVAILABLE));
    }
    WANTED.lock().unwrap().push(*a);
    wake().map_err(|_| RegisterError::Os(UNAVAILABLE))
}

pub(super) fn unregister(a: &Accelerator) {
    WANTED.lock().unwrap().retain(|wanted| wanted != a);
    let _ = wake();
}

fn wake() -> std::io::Result<()> {
    let mut worker = WORKER.lock().unwrap();
    if worker.as_ref().is_none_or(Sender::is_closed) {
        let (sender, changes) = smol::channel::bounded(1);
        std::thread::Builder::new()
            .name("argus-hotkey".into())
            .spawn(move || smol::block_on(serve(changes)))?;
        *worker = Some(sender);
    }
    if let Some(worker) = &*worker {
        // One notice is enough: the worker reads `WANTED` itself.
        let _ = worker.try_send(());
    }
    Ok(())
}

fn wanted() -> Option<Accelerator> {
    WANTED.lock().unwrap().last().copied()
}

async fn serve(changes: Receiver<()>) {
    let mut connection = None;
    let mut held: Option<(Accelerator, OwnedObjectPath)> = None;
    while changes.recv().await.is_ok() {
        smol::Timer::after(SETTLE).await;
        let next = wanted();
        if held.as_ref().map(|(a, _)| *a) == next {
            continue;
        }
        if let (Some((_, session)), Some(bus)) = (held.take(), &connection) {
            close(bus, &session).await;
        }
        let Some(a) = next else {
            continue;
        };
        if connection.is_none() {
            connection = connect().await;
        }
        let Some(bus) = &connection else {
            super::hotkey::refused(&a, UNAVAILABLE);
            continue;
        };
        match bind(bus, &a).await {
            Ok(session) => held = Some((a, session)),
            Err(failure) => {
                log::warn!("hotkey: {}", failure.kind());
                super::hotkey::refused(&a, failure.code());
            }
        }
    }
}

enum Failure {
    Bus,
    Refused,
}

impl Failure {
    fn kind(&self) -> &'static str {
        match self {
            Self::Bus => "the desktop offers no global shortcuts",
            Self::Refused => "the desktop did not grant the shortcut",
        }
    }

    fn code(&self) -> u32 {
        match self {
            Self::Bus => UNAVAILABLE,
            Self::Refused => REFUSED,
        }
    }
}

impl From<zbus::Error> for Failure {
    fn from(_: zbus::Error) -> Self {
        Self::Bus
    }
}

/// A connection of its own: the portal ties the program's name to it, and
/// takes one only before anything else is asked.
async fn connect() -> Option<Portal> {
    let bus = zbus::Connection::session().await.ok()?;
    if let Some(host) = super::HOST.get() {
        let id = host.config().identifier.clone();
        let named = bus
            .call_method(
                Some(PORTAL),
                DESKTOP,
                Some("org.freedesktop.host.portal.Registry"),
                "Register",
                &(id.as_str(), HashMap::<&str, Value>::new()),
            )
            .await;
        if named.is_err() {
            // Older portals tell the program by the unit it runs in.
            log::info!("hotkey: the portal took no program name");
        }
    }
    let presses = bus.clone();
    let listening = zbus::Proxy::new(&presses, PORTAL, DESKTOP, SHORTCUTS)
        .await
        .ok()?
        .receive_signal("Activated")
        .await
        .ok()?;
    std::thread::Builder::new()
        .name("argus-hotkey-press".into())
        .spawn(move || {
            smol::block_on(async move {
                let mut listening = listening;
                while let Some(press) = listening.next().await {
                    if let Some(token) = press_token(&press) {
                        crate::platform::wayland::note_token(token);
                    }
                    if let Some(host) = super::HOST.get() {
                        super::toggle_main(host);
                    }
                }
            });
        })
        .ok()?;
    Some(Portal {
        bus,
        name: PORTAL.into(),
    })
}

/// The token that comes with a press, by which Wayland lets the window take
/// the keyboard.
fn press_token(press: &zbus::Message) -> Option<String> {
    type Press = (OwnedObjectPath, String, u64, Results);
    let body = press.body();
    let (.., mut options) = body.deserialize::<Press>().ok()?;
    options.remove("activation_token")?.try_into().ok()
}

/// The portal as one connection reaches it, under its name on the bus.
struct Portal {
    bus: zbus::Connection,
    name: String,
}

impl Portal {
    async fn call<B>(&self, method: &str, body: &B) -> zbus::Result<()>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.bus
            .call_method(
                Some(self.name.as_str()),
                DESKTOP,
                Some(SHORTCUTS),
                method,
                body,
            )
            .await
            .map(|_| ())
    }
}

async fn close(Portal { bus, name }: &Portal, session: &OwnedObjectPath) {
    let _ = bus
        .call_method(Some(name.as_str()), session, Some(SESSION), "Close", &())
        .await;
}

/// Opens a session and asks for the combination in it.
async fn bind(portal: &Portal, a: &Accelerator) -> Result<OwnedObjectPath, Failure> {
    let session_token = token();
    let results = request(portal, |handle| {
        let options = HashMap::from([
            ("handle_token", Value::from(handle.to_owned())),
            ("session_handle_token", Value::from(session_token.clone())),
        ]);
        ("CreateSession", options)
    })
    .await?;
    let session = results
        .get("session_handle")
        .and_then(|value| <&str>::try_from(value).ok())
        .and_then(|path| OwnedObjectPath::try_from(path).ok())
        .ok_or(Failure::Bus)?;
    let answer = bind_in(portal, &session, a).await;
    match answer {
        Ok(()) => Ok(session),
        Err(failure) => {
            close(portal, &session).await;
            Err(failure)
        }
    }
}

async fn bind_in(
    portal: &Portal,
    session: &OwnedObjectPath,
    a: &Accelerator,
) -> Result<(), Failure> {
    let trigger = trigger(a).ok_or(Failure::Refused)?;
    let description = argus_core::tr!("settings.hotkey.title");
    // The name holds the combination: the desktop keeps the keys given to a
    // name it knows, so a new combination needs a new one.
    let name = format!("toggle-{}", a.canonical().to_ascii_lowercase());
    let handle = token();
    let mut response = responses(portal, &handle).await?;
    let shortcuts = vec![(
        name,
        HashMap::from([
            ("description", Value::from(description)),
            ("preferred_trigger", Value::from(trigger)),
        ]),
    )];
    let options = HashMap::from([("handle_token", Value::from(handle))]);
    let session: &ObjectPath = session;
    portal
        .call("BindShortcuts", &(session, shortcuts, "", options))
        .await?;
    let results = answered(&mut response).await?;
    // Without an entry the desktop has bound nothing.
    let bound = results
        .get("shortcuts")
        .is_some_and(|value| matches!(&**value, Value::Array(shortcuts) if !shortcuts.is_empty()));
    if bound { Ok(()) } else { Err(Failure::Refused) }
}

type Results = HashMap<String, OwnedValue>;

/// Calls a method that takes its options alone, and waits for the answer.
async fn request<'a>(
    portal: &Portal,
    call: impl FnOnce(&str) -> (&'static str, HashMap<&'static str, Value<'a>>),
) -> Result<Results, Failure> {
    let handle = token();
    let mut response = responses(portal, &handle).await?;
    let (method, options) = call(&handle);
    portal.call(method, &(options,)).await?;
    answered(&mut response).await
}

/// The answers to the request with this token, listened for before it is
/// made so that none is missed.
async fn responses(
    Portal { bus, name }: &Portal,
    handle: &str,
) -> Result<zbus::proxy::SignalStream<'static>, Failure> {
    let sender = bus.unique_name().ok_or(Failure::Bus)?;
    let sender = sender.trim_start_matches(':').replace('.', "_");
    let path = format!("{DESKTOP}/request/{sender}/{handle}");
    let proxy = zbus::Proxy::new_owned(bus.clone(), name.clone(), path, REQUEST).await?;
    Ok(proxy.receive_signal("Response").await?)
}

async fn answered(responses: &mut zbus::proxy::SignalStream<'static>) -> Result<Results, Failure> {
    // The user may take a while over the desktop's question.
    let limit = async {
        smol::Timer::after(Duration::from_secs(600)).await;
        None
    };
    let message = responses.next().or(limit).await.ok_or(Failure::Refused)?;
    let (code, results): (u32, Results) = message.body().deserialize()?;
    if code == 0 {
        Ok(results)
    } else {
        Err(Failure::Refused)
    }
}

fn token() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!("argus{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// The combination as the shortcuts specification writes it:
/// `CTRL+ALT+a`, the key by the name of its symbol.
fn trigger(a: &Accelerator) -> Option<String> {
    let key = keys::symbol_name(&a.key().code)?;
    let mut text = String::new();
    for (modifier, name) in [
        (CTRL, "CTRL"),
        (ALT, "ALT"),
        (SHIFT, "SHIFT"),
        (WIN, "LOGO"),
    ] {
        if a.modifiers() & modifier != 0 {
            text.push_str(name);
            text.push('+');
        }
    }
    text.push_str(&key);
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::{DESKTOP, Failure, Portal, bind, trigger};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::{ObjectPath, OwnedValue, Value};

    /// What binding came to, and the names and keys the desktop was asked for.
    type Bound = (Result<(), Failure>, Vec<(String, String)>);
    type Shortcuts = Vec<(String, HashMap<String, OwnedValue>)>;

    /// Answers as a desktop does; `grants` is what the user says.
    struct Fake {
        grants: bool,
        asked: Arc<Mutex<Vec<(String, String)>>>,
    }

    fn text(options: &HashMap<String, OwnedValue>, key: &str) -> String {
        <&str>::try_from(&options[key]).unwrap().to_owned()
    }

    async fn respond(
        bus: &zbus::Connection,
        header: &zbus::message::Header<'_>,
        options: &HashMap<String, OwnedValue>,
        code: u32,
        results: HashMap<&str, Value<'_>>,
    ) -> zbus::zvariant::OwnedObjectPath {
        let caller = header.sender().unwrap();
        let place = caller.trim_start_matches(':').replace('.', "_");
        let path = format!(
            "{DESKTOP}/request/{place}/{}",
            text(options, "handle_token")
        );
        bus.emit_signal(
            Some(caller.to_owned()),
            path.as_str(),
            super::REQUEST,
            "Response",
            &(code, results),
        )
        .await
        .unwrap();
        ObjectPath::try_from(path).unwrap().into()
    }

    #[zbus::interface(name = "org.freedesktop.portal.GlobalShortcuts")]
    impl Fake {
        async fn create_session(
            &self,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] bus: &zbus::Connection,
        ) -> zbus::zvariant::OwnedObjectPath {
            let session = format!(
                "{DESKTOP}/session/{}",
                text(&options, "session_handle_token")
            );
            let results = HashMap::from([("session_handle", Value::from(session))]);
            respond(bus, &header, &options, 0, results).await
        }

        async fn bind_shortcuts(
            &self,
            _session: ObjectPath<'_>,
            shortcuts: Shortcuts,
            _parent: &str,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] bus: &zbus::Connection,
        ) -> zbus::zvariant::OwnedObjectPath {
            for (name, about) in &shortcuts {
                let asked = (name.clone(), text(about, "preferred_trigger"));
                self.asked.lock().unwrap().push(asked);
            }
            let bound: Vec<(String, HashMap<String, Value>)> = shortcuts
                .into_iter()
                .map(|(name, _)| (name, HashMap::new()))
                .collect();
            let results = HashMap::from([("shortcuts", Value::from(bound))]);
            let (code, results) = if self.grants {
                (0, results)
            } else {
                (1, HashMap::new())
            };
            respond(bus, &header, &options, code, results).await
        }
    }

    /// What binding `Ctrl+Alt+A` comes to, and what the desktop was asked;
    /// nothing where the tests run without a session bus.
    fn bound(grants: bool) -> Option<Bound> {
        smol::block_on(async {
            let asked = Arc::default();
            let fake = Fake {
                grants,
                asked: Arc::clone(&asked),
            };
            let server = zbus::connection::Builder::session()
                .ok()?
                .serve_at(DESKTOP, fake)
                .unwrap()
                .build()
                .await
                .ok()?;
            let portal = Portal {
                bus: zbus::Connection::session().await.ok()?,
                name: server.unique_name()?.to_string(),
            };
            let a = crate::hotkey::parse("Ctrl+Alt+KeyA").unwrap();
            let answer = bind(&portal, &a).await.map(|_| ());
            let asked = asked.lock().unwrap().clone();
            Some((answer, asked))
        })
    }

    #[test]
    fn the_desktop_is_asked_once_and_its_answer_counts() {
        let Some((answer, asked)) = bound(true) else {
            return;
        };
        assert!(answer.is_ok());
        let expected = ("toggle-ctrl+alt+keya".to_owned(), "CTRL+ALT+a".to_owned());
        assert_eq!(asked, [expected]);
        let (answer, _) = bound(false).unwrap();
        assert!(matches!(answer, Err(Failure::Refused)));
    }

    #[test]
    fn combinations_are_written_as_the_specification_has_them() {
        for (stored, expected) in [
            ("Ctrl+Alt+KeyA", "CTRL+ALT+a"),
            ("Ctrl+Shift+Super+Digit5", "CTRL+SHIFT+LOGO+5"),
            ("Alt+PageUp", "ALT+Prior"),
            ("F13", "F13"),
            ("Ctrl+Backquote", "CTRL+grave"),
        ] {
            let a = crate::hotkey::parse(stored).unwrap();
            assert_eq!(trigger(&a).as_deref(), Some(expected), "{stored}");
        }
    }
}
