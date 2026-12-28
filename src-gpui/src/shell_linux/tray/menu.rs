//! The tray icon's menu (`com.canonical.dbusmenu`): the readings, the main
//! window, and leaving Argus.

use std::collections::HashMap;
use std::sync::Mutex;

use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Structure, Value};

use super::{Board, MENU};
use crate::native_runtime::Host;

const ROOT: i32 = 0;
const READINGS: i32 = 1;
const LINE: i32 = 2;
const SHOW: i32 = 3;
const QUIT: i32 = 4;
const ITEMS: [i32; 4] = [READINGS, LINE, SHOW, QUIT];

type Properties = HashMap<String, OwnedValue>;
/// An item's number, its properties and the items below it.
type Layout = (i32, Properties, Vec<OwnedValue>);

struct Told {
    revision: u32,
    /// The readings the menu was last given out with.
    readings: String,
}

pub(super) struct Menu {
    host: Host,
    board: Board,
    told: Mutex<Told>,
}

fn owned(value: impl Into<Value<'static>>) -> Option<OwnedValue> {
    value.into().try_into().ok()
}

impl Menu {
    pub fn new(host: Host, board: Board) -> Self {
        Self {
            host,
            board,
            told: Mutex::new(Told {
                revision: 1,
                readings: String::new(),
            }),
        }
    }

    /// The menu reads differently now.
    pub async fn changed(connection: &zbus::Connection) -> zbus::Result<()> {
        let menu = connection
            .object_server()
            .interface::<_, Self>(MENU)
            .await?;
        let revision = {
            let menu = menu.get().await;
            let mut told = menu.told.lock().unwrap();
            told.revision += 1;
            told.revision
        };
        Self::layout_updated(menu.signal_emitter(), revision, ROOT).await
    }

    /// The readings in one line, without the title above them.
    fn readings(&self) -> String {
        let shown = self.board.lock().unwrap();
        match shown.tooltip.split_once('\n') {
            Some((_, readings)) => readings.to_owned(),
            None => shown.tooltip.clone(),
        }
    }

    fn properties(&self, item: i32) -> Properties {
        // An underscore marks the letter that picks an item.
        let text = |text: String| owned(text.replace('_', "__"));
        let pairs = match item {
            ROOT => vec![("children-display", owned("submenu"))],
            READINGS => vec![("label", text(self.readings())), ("enabled", owned(false))],
            LINE => vec![("type", owned("separator"))],
            SHOW => vec![("label", text(argus_core::tr!("tray.show").to_string()))],
            QUIT => vec![("label", text(argus_core::tr!("tray.quit").to_string()))],
            _ => Vec::new(),
        };
        pairs
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?)))
            .collect()
    }

    fn chosen(&self, item: i32, event: &str) {
        if event != "clicked" {
            return;
        }
        match item {
            SHOW => crate::shell::show_main(&self.host),
            QUIT => self.host.exit(0),
            _ => {}
        }
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_layout(&self, parent: i32, depth: i32, _names: Vec<String>) -> (u32, Layout) {
        let readings = self.readings();
        let revision = {
            let mut told = self.told.lock().unwrap();
            told.readings = readings;
            told.revision
        };
        let children = if parent == ROOT && depth != 0 {
            ITEMS
                .iter()
                .filter_map(|&item| {
                    let below: Vec<OwnedValue> = Vec::new();
                    owned(Structure::from((item, self.properties(item), below)))
                })
                .collect()
        } else {
            Vec::new()
        };
        (revision, (parent, self.properties(parent), children))
    }

    fn get_group_properties(&self, items: Vec<i32>, _names: Vec<String>) -> Vec<(i32, Properties)> {
        let items = if items.is_empty() {
            ITEMS.to_vec()
        } else {
            items
        };
        items
            .into_iter()
            .map(|item| (item, self.properties(item)))
            .collect()
    }

    fn get_property(&self, item: i32, name: &str) -> zbus::fdo::Result<OwnedValue> {
        self.properties(item)
            .remove(name)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("no such property".into()))
    }

    fn event(&self, item: i32, event: &str, _data: Value<'_>, _time: u32) {
        self.chosen(item, event);
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (item, event, ..) in events {
            self.chosen(item, &event);
        }
        Vec::new()
    }

    /// Whether the menu is to be read again: the readings moved on since.
    async fn about_to_show(
        &self,
        item: i32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        let readings = self.readings();
        let revision = {
            let mut told = self.told.lock().unwrap();
            if item != ROOT || told.readings == readings {
                return Ok(false);
            }
            told.revision += 1;
            told.revision
        };
        Self::layout_updated(&emitter, revision, ROOT).await?;
        Ok(true)
    }

    fn about_to_show_group(&self, items: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let stale = self.told.lock().unwrap().readings != self.readings();
        let updates = items
            .into_iter()
            .filter(|item| stale && *item == ROOT)
            .collect();
        (updates, Vec::new())
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn items_properties_updated(
        emitter: &SignalEmitter<'_>,
        updated: Vec<(i32, Properties)>,
        removed: Vec<(i32, Vec<String>)>,
    ) -> zbus::Result<()>;
}
