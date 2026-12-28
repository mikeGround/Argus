//! Application icons for Linux processes.
//!
//! Each process is matched to the desktop entry of the app it belongs to:
//! first by its own program (a desktop entry that launches it), then by the
//! systemd unit the desktop launched the app in (`app-flatpak-<id>-….scope`,
//! `app-gnome-<id>-….scope`, `dbus-:1.1-<id>@0.service`), so a sandbox's
//! helpers and an app's child processes show the app's icon. The entry's
//! `Icon` is looked up in the current icon theme, its parents and hicolor,
//! as the freedesktop icon theme specification describes, and rendered to a
//! small PNG the interface shows like a Windows executable's icon.
//!
//! A process matched to an app the menu lists also joins that app's row
//! under "Apps": every such process carries the desktop file ID as its app
//! ID (what groups a packaged Windows app), and one of them, the app's own
//! program where it runs, stands for the app with the menu's name.
//!
//! Matching and rendering run on their own thread: a process seen for the
//! first time gets its icon in a later sample.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use crate::meta::MetaStore;
use crate::process::ProcessRow;

/// Edge of the rendered icons, in pixels: the size Windows extracts.
const ICON_SIZE: u32 = 32;
const MAX_PENDING: usize = 2048;
/// How often the application folders are looked at for apps installed or
/// removed since the index was built.
const RESCAN_EVERY: Duration = Duration::from_secs(15);
const MAX_ICON_FILE: u64 = 4 * 1024 * 1024;

type Key = (u32, i64);

/// An app the menu lists, as its processes carry it.
struct App {
    id: Arc<str>,
    name: Arc<str>,
}

/// What a process was matched to.
#[derive(Clone, Default)]
struct Resolved {
    icon: Option<u32>,
    app: Option<Arc<App>>,
    /// The process runs the program the app's menu entry launches.
    own_program: bool,
}

#[derive(Default)]
struct Shared {
    by_process: HashMap<Key, Resolved>,
    pending: HashSet<Key>,
}

/// Programs that start or sandbox an app rather than being it: the row of
/// an app none of whose processes runs its own program goes by another.
fn helper_program(name: &str) -> bool {
    generic_program(name)
        || name == "bwrap"
        || name.starts_with("flatpak-")
        || name == "xdg-dbus-proxy"
        || name == "cat"
}

pub(super) struct AppIcons {
    shared: Arc<Mutex<Shared>>,
    queue: SyncSender<(Key, Arc<str>)>,
}

impl AppIcons {
    /// Starts the resolver thread; `None` when it cannot be started.
    pub(super) fn new(meta: Arc<MetaStore>) -> Option<Self> {
        let (queue, rx) = mpsc::sync_channel(MAX_PENDING);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let weak = Arc::downgrade(&shared);
        std::thread::Builder::new()
            .name("argus-app-icons".into())
            .spawn(move || worker(meta, weak, rx))
            .inspect_err(|error| {
                crate::diagnostics::warn("app icon worker creation", crate::diagnostics::io(error))
            })
            .ok()?;
        Some(Self { shared, queue })
    }

    /// Gives every row the icon and app resolved for its process, queues
    /// the processes not resolved yet and forgets the ones that ended.
    pub(super) fn assign(&self, rows: &mut [ProcessRow]) {
        let mut shared = self.shared.lock().unwrap();
        let Shared {
            by_process,
            pending,
        } = &mut *shared;
        let mut live = HashSet::with_capacity(rows.len());
        // Row indices of each app's processes.
        type Rows = Vec<(usize, bool)>;
        let mut apps: HashMap<Arc<str>, (Arc<App>, Rows)> = HashMap::new();
        for (index, row) in rows.iter_mut().enumerate() {
            let key = (row.pid, row.create_time.0);
            live.insert(key);
            match by_process.get(&key) {
                Some(resolved) => {
                    row.icon = resolved.icon;
                    if let Some(app) = &resolved.app {
                        row.app_id = Some(app.id.clone());
                        apps.entry(app.id.clone())
                            .or_insert_with(|| (app.clone(), Vec::new()))
                            .1
                            .push((index, resolved.own_program));
                    }
                }
                None => {
                    if !pending.contains(&key)
                        && self.queue.try_send((key, row.name.clone())).is_ok()
                    {
                        pending.insert(key);
                    }
                }
            }
        }
        by_process.retain(|key, _| live.contains(key));
        pending.retain(|key| live.contains(key));
        drop(shared);
        for (app, members) in apps.into_values() {
            if let Some(lead) = app_lead(rows, &members) {
                let row = &mut rows[lead];
                row.app_window = true;
                row.description = Some(app.name.clone());
            }
        }
    }
}

/// The process that stands for an app: the earliest running the app's own
/// program, else the earliest that is not a launcher or sandbox, else the
/// earliest.
fn app_lead(rows: &[ProcessRow], members: &[(usize, bool)]) -> Option<usize> {
    let earliest = |filter: &dyn Fn(usize, bool) -> bool| {
        members
            .iter()
            .filter(|&&(index, own)| filter(index, own))
            .min_by_key(|&&(index, _)| (rows[index].create_time.0, rows[index].pid))
            .map(|&(index, _)| index)
    };
    earliest(&|_, own| own)
        .or_else(|| earliest(&|index, _| !helper_program(&rows[index].name)))
        .or_else(|| earliest(&|_, _| true))
}

fn worker(meta: Arc<MetaStore>, shared: Weak<Mutex<Shared>>, rx: Receiver<(Key, Arc<str>)>) {
    let mut resolver = Resolver::new();
    while let Ok((key, name)) = rx.recv() {
        let resolved = match resolver.app_of(key.0, &name) {
            Some((id, own_program)) => Resolved {
                icon: resolver.icon_of(&id, &meta),
                app: resolver.listed_app(&id),
                own_program,
            },
            None => Resolved::default(),
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let mut shared = shared.lock().unwrap();
        // A process that ended while queued is no longer pending.
        if shared.pending.remove(&key) {
            shared.by_process.insert(key, resolved);
        }
    }
}

struct DesktopApp {
    icon: Option<String>,
    /// The menu lists it: it has a row under "Apps", named `name`.
    listed: Option<Arc<App>>,
}

#[derive(Default)]
struct DesktopIndex {
    /// By lower-cased desktop file ID.
    by_id: HashMap<String, DesktopApp>,
    /// Desktop file ID by the file name of the program it launches.
    by_program: HashMap<String, (String, bool)>,
}

struct Resolver {
    index: DesktopIndex,
    stamps: Vec<(PathBuf, Option<SystemTime>)>,
    checked: Option<Instant>,
    theme: Option<IconTheme>,
    /// Icon by desktop file ID.
    icons: HashMap<String, Option<u32>>,
}

impl Resolver {
    fn new() -> Self {
        Self {
            index: DesktopIndex::default(),
            stamps: Vec::new(),
            checked: None,
            theme: None,
            icons: HashMap::new(),
        }
    }

    fn refresh(&mut self) {
        let now = Instant::now();
        if self
            .checked
            .is_some_and(|at| now.saturating_duration_since(at) < RESCAN_EVERY)
        {
            return;
        }
        self.checked = Some(now);
        let dirs = application_dirs();
        let stamps: Vec<_> = dirs
            .iter()
            .map(|dir| (dir.clone(), modified(dir)))
            .collect();
        if stamps != self.stamps {
            self.index = DesktopIndex::scan(&dirs);
            self.stamps = stamps;
            self.icons.clear();
        }
    }

    /// The desktop file ID of the app process `pid` (named `name`) belongs
    /// to, and whether the process runs that app's own program.
    fn app_of(&mut self, pid: u32, name: &str) -> Option<(String, bool)> {
        self.refresh();
        let has_icon = |id: &str| {
            self.index
                .by_id
                .get(&id.to_lowercase())
                .is_some_and(|app| app.icon.is_some())
        };
        // The menu entry of the program itself wins; an entry the menu
        // hides (a URL handler, a web app's runtime) or one without an
        // icon gives way to the app the process was launched in.
        let program = self
            .index
            .by_program
            .get(name)
            .filter(|(id, _)| has_icon(id))
            .cloned();
        if let Some((id, true)) = program {
            return Some((id, true));
        }
        let unit_app = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .ok()
            .and_then(|cgroup| {
                let unit = cgroup
                    .lines()
                    .find_map(|line| line.strip_prefix("0::"))?
                    .rsplit('/')
                    .next()?
                    .to_owned();
                unit_app_ids(&unit).into_iter().find(|id| has_icon(id))
            });
        unit_app
            .map(|id| (id, false))
            .or(program.map(|(id, _)| (id, true)))
    }

    fn listed_app(&self, id: &str) -> Option<Arc<App>> {
        self.index.by_id.get(&id.to_lowercase())?.listed.clone()
    }

    fn icon_of(&mut self, id: &str, meta: &MetaStore) -> Option<u32> {
        let key = id.to_lowercase();
        if let Some(icon) = self.icons.get(&key) {
            return *icon;
        }
        let name = self.index.by_id.get(&key)?.icon.clone();
        let theme = self.theme.get_or_insert_with(IconTheme::current);
        let icon = name
            .and_then(|name| resolve_icon(theme, &name))
            .and_then(|png| meta.intern_icon(png));
        self.icons.insert(key, icon);
        icon
    }
}

/// Themed icons by name for callers outside the process rows (the
/// autostart entries), resolved on the caller's thread and kept.
static NAMED: Mutex<Option<NamedIcons>> = Mutex::new(None);

struct NamedIcons {
    theme: IconTheme,
    icons: HashMap<String, Option<u32>>,
}

/// The icon `name` (a themed icon name or a file) as a metadata store
/// icon ID.
pub(crate) fn icon_by_name(meta: &MetaStore, name: &str) -> Option<u32> {
    let mut named = NAMED.lock().unwrap();
    let named = named.get_or_insert_with(|| NamedIcons {
        theme: IconTheme::current(),
        icons: HashMap::new(),
    });
    if let Some(icon) = named.icons.get(name) {
        return *icon;
    }
    let icon = resolve_icon(&named.theme, name).and_then(|png| meta.intern_icon(png));
    named.icons.insert(name.to_owned(), icon);
    icon
}

/// The full-colour icon `name` rendered as PNG. Symbolic icons are
/// single-colour glyphs drawn for the theme's text colour: only their
/// full-colour form is shown.
fn resolve_icon(theme: &IconTheme, name: &str) -> Option<Vec<u8>> {
    let name = name.strip_suffix("-symbolic").unwrap_or(name);
    let path = theme.find(name)?;
    if path.to_string_lossy().ends_with("-symbolic.svg") {
        return None;
    }
    render_icon(&path)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))
}

fn data_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = data_home().into_iter().collect();
    let system = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for dir in system.split(':').map(PathBuf::from) {
        if dir.is_absolute() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn application_dirs() -> Vec<PathBuf> {
    data_dirs()
        .into_iter()
        .map(|dir| dir.join("applications"))
        .collect()
}

/// The `[Desktop Entry]` keys of a desktop file.
fn desktop_keys(text: &str) -> HashMap<&str, &str> {
    let mut keys = HashMap::new();
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            if in_entry {
                break;
            }
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            keys.entry(key.trim()).or_insert(value.trim());
        }
    }
    keys
}

/// The user's languages, most preferred first, as desktop files tag
/// localized keys (`pl_PL`, then `pl`).
fn locales() -> Vec<String> {
    let mut list = Vec::new();
    let mut push = |tag: &str| {
        let tag = tag.split(['.', '@']).next().unwrap_or("");
        if tag.is_empty() || tag == "C" || tag == "POSIX" {
            return;
        }
        for candidate in [Some(tag), tag.split_once('_').map(|(lang, _)| lang)]
            .into_iter()
            .flatten()
        {
            if !list.iter().any(|t| t == candidate) {
                list.push(candidate.to_owned());
            }
        }
    };
    if let Ok(languages) = std::env::var("LANGUAGE") {
        languages.split(':').for_each(&mut push);
    }
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(var)
            && !value.is_empty()
        {
            push(&value);
            break;
        }
    }
    list
}

/// The value of `key` in the user's language, else the unlocalized one.
fn localized(keys: &HashMap<&str, &str>, key: &str) -> Option<String> {
    static LOCALES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LOCALES
        .get_or_init(locales)
        .iter()
        .find_map(|tag| keys.get(format!("{key}[{tag}]").as_str()))
        .or_else(|| keys.get(key))
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string())
}

/// Launchers and interpreters an `Exec` line names before the real
/// program: a desktop entry that runs one says nothing about which
/// process is its app.
fn generic_program(name: &str) -> bool {
    matches!(
        name,
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "env"
            | "flatpak"
            | "snap"
            | "perl"
            | "ruby"
            | "node"
            | "java"
            | "gjs"
            | "sudo"
            | "pkexec"
            | "xdg-open"
            | "gio"
            | "gtk-launch"
            | "gapplication"
            | "wine"
            | "mono"
            | "dbus-send"
            | "systemd-run"
    ) || name.starts_with("python")
}

/// File name of the program an `Exec` or `TryExec` value runs.
fn program_name(exec: &str) -> Option<&str> {
    let first = exec.split_whitespace().next()?;
    let first = first.trim_matches(|c| c == '"' || c == '\'');
    let name = first.rsplit('/').next()?;
    (!name.is_empty() && !name.contains('=') && !generic_program(name)).then_some(name)
}

impl DesktopIndex {
    fn scan(dirs: &[PathBuf]) -> Self {
        let mut index = Self::default();
        for dir in dirs {
            index.scan_dir(dir, "", 0);
        }
        index
    }

    fn scan_dir(&mut self, dir: &Path, prefix: &str, depth: u32) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if path.is_dir() {
                if depth < 3 {
                    self.scan_dir(&path, &format!("{prefix}{name}-"), depth + 1);
                }
                continue;
            }
            let Some(stem) = name.strip_suffix(".desktop") else {
                continue;
            };
            let id = format!("{prefix}{stem}");
            // A desktop file ID earlier in the search path hides the
            // later ones, a hidden one included.
            if self.by_id.contains_key(&id.to_lowercase()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            self.add(&id, &text);
        }
    }

    fn add(&mut self, id: &str, text: &str) {
        let keys = desktop_keys(text);
        let hidden = keys.get("Hidden").is_some_and(|v| *v == "true");
        let application = keys.get("Type").is_none_or(|v| *v == "Application");
        let icon = keys
            .get("Icon")
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string());
        let shown = !keys.get("NoDisplay").is_some_and(|v| *v == "true");
        let usable = !hidden && application;
        let listed = (usable && shown)
            .then(|| localized(&keys, "Name"))
            .flatten()
            .map(|name| {
                Arc::new(App {
                    id: id.into(),
                    name: name.into(),
                })
            });
        self.by_id.insert(
            id.to_lowercase(),
            DesktopApp {
                icon: usable.then_some(icon).flatten(),
                listed,
            },
        );
        if !usable {
            return;
        }
        for key in ["Exec", "TryExec"] {
            let Some(program) = keys.get(key).and_then(|v| program_name(v)) else {
                continue;
            };
            match self.by_program.get(program) {
                // An entry the menu shows beats one it hides (a URL or
                // file handler of the same program).
                Some((_, true)) => {}
                Some((_, false)) if !shown => {}
                _ => {
                    self.by_program
                        .insert(program.to_owned(), (id.to_owned(), shown));
                }
            }
        }
    }
}

/// Undoes systemd's `\xNN` escapes in a unit name.
fn unescape_unit(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && bytes.get(i + 1) == Some(&b'x')
            && let Some(hex) = name.get(i + 2..i + 4)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The app IDs a desktop's unit name may carry, most specific first:
/// `app[-<launcher>]-<id>-<random>.scope`, `app[-<launcher>]-<id>@<random>.service`
/// (the systemd desktop environment convention) and the D-Bus activated
/// `dbus-:<bus>-<id>@<n>.service`.
fn unit_app_ids(unit: &str) -> Vec<String> {
    let unit = unescape_unit(unit);
    let mut ids = Vec::new();
    if let Some(rest) = unit.strip_suffix(".scope") {
        if let Some(rest) = rest.strip_prefix("app-")
            && let Some((app, random)) = rest.rsplit_once('-')
            && !random.is_empty()
            && random.chars().all(|c| c.is_ascii_alphanumeric())
        {
            launcher_variants(app, &mut ids);
        }
    } else if let Some(rest) = unit.strip_suffix(".service") {
        let rest = rest.split_once('@').map_or(rest, |(name, _)| name);
        if let Some(rest) = rest.strip_prefix("app-") {
            launcher_variants(rest, &mut ids);
        } else if let Some(rest) = rest.strip_prefix("dbus-") {
            let rest = match rest.strip_prefix(':') {
                Some(bus) => bus.split_once('-').map_or("", |(_, id)| id),
                None => rest,
            };
            if !rest.is_empty() {
                ids.push(rest.to_owned());
            }
        }
    }
    ids
}

/// `<launcher>-<id>` or `<id>`: the launcher part is optional, so both
/// readings are tried, the whole name first.
fn launcher_variants(app: &str, ids: &mut Vec<String>) {
    if app.is_empty() {
        return;
    }
    ids.push(app.to_owned());
    if let Some((_, id)) = app.split_once('-')
        && !id.is_empty()
    {
        ids.push(id.to_owned());
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum DirKind {
    Fixed,
    Scalable,
    Threshold,
}

#[derive(Debug)]
struct ThemeDir {
    path: String,
    size: u32,
    scale: u32,
    min: u32,
    max: u32,
    threshold: u32,
    kind: DirKind,
}

impl ThemeDir {
    /// How far the directory's icons are from the wanted pixel size.
    fn distance(&self, want: u32) -> u32 {
        let (low, high) = match self.kind {
            DirKind::Fixed => (self.size, self.size),
            DirKind::Scalable => (self.min, self.max),
            DirKind::Threshold => (
                self.size.saturating_sub(self.threshold),
                self.size + self.threshold,
            ),
        };
        let (low, high) = (low * self.scale, high * self.scale);
        if want < low {
            low - want
        } else {
            want.saturating_sub(high)
        }
    }
}

struct Theme {
    name: String,
    dirs: Vec<ThemeDir>,
}

struct IconTheme {
    bases: Vec<PathBuf>,
    themes: Vec<Theme>,
    pixmaps: Vec<PathBuf>,
}

/// The icon theme the desktop is set to, read once.
fn current_theme_name() -> Option<String> {
    let from_gsettings = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "icon-theme"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|text| text.trim().trim_matches('\'').to_owned())
        .filter(|name| !name.is_empty());
    if from_gsettings.is_some() {
        return from_gsettings;
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    let text = std::fs::read_to_string(config.join("gtk-3.0/settings.ini")).ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "gtk-icon-theme-name")
            .then(|| value.trim().trim_matches('"').to_owned())
            .filter(|v| !v.is_empty())
    })
}

fn parse_theme_index(text: &str) -> (Vec<ThemeDir>, Vec<String>) {
    let mut sections: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
    let mut current = "";
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = name;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            sections
                .entry(current)
                .or_default()
                .entry(key.trim())
                .or_insert(value.trim());
        }
    }
    let Some(head) = sections.get("Icon Theme") else {
        return (Vec::new(), Vec::new());
    };
    let list = |key: &str| -> Vec<String> {
        head.get(key)
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let inherits = list("Inherits");
    let mut names = list("Directories");
    names.extend(list("ScaledDirectories"));
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(keys) = sections.get(name.as_str()) else {
            continue;
        };
        let number = |key: &str| keys.get(key).and_then(|v| v.parse::<u32>().ok());
        let Some(size) = number("Size").filter(|s| *s > 0) else {
            continue;
        };
        let kind = match keys.get("Type").copied() {
            Some("Fixed") => DirKind::Fixed,
            Some("Scalable") => DirKind::Scalable,
            _ => DirKind::Threshold,
        };
        dirs.push(ThemeDir {
            path: name,
            size,
            scale: number("Scale").filter(|s| *s > 0).unwrap_or(1),
            min: number("MinSize").unwrap_or(size),
            max: number("MaxSize").unwrap_or(size),
            threshold: number("Threshold").unwrap_or(2),
            kind,
        });
    }
    (dirs, inherits)
}

impl IconTheme {
    fn current() -> Self {
        let name = current_theme_name().unwrap_or_else(|| "hicolor".into());
        let mut bases = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            bases.push(PathBuf::from(home).join(".icons"));
        }
        let data = data_dirs();
        bases.extend(data.iter().map(|d| d.join("icons")));
        let mut pixmaps: Vec<PathBuf> = data.iter().map(|d| d.join("pixmaps")).collect();
        if !pixmaps.iter().any(|p| p == Path::new("/usr/share/pixmaps")) {
            pixmaps.push("/usr/share/pixmaps".into());
        }
        Self::load(bases, &name, pixmaps)
    }

    fn load(bases: Vec<PathBuf>, name: &str, pixmaps: Vec<PathBuf>) -> Self {
        let mut themes = Vec::new();
        let mut queue = vec![name.to_owned()];
        let mut seen = HashSet::new();
        while let Some(theme) = queue.pop() {
            if !seen.insert(theme.clone()) || seen.len() > 16 {
                continue;
            }
            let Some(text) = bases.iter().find_map(|base| {
                std::fs::read_to_string(base.join(&theme).join("index.theme")).ok()
            }) else {
                continue;
            };
            let (dirs, inherits) = parse_theme_index(&text);
            themes.push(Theme { name: theme, dirs });
            // Parents in the order given, before their own parents.
            for parent in inherits.into_iter().rev() {
                queue.push(parent);
            }
        }
        if !seen.contains("hicolor") {
            let text = bases.iter().find_map(|base| {
                std::fs::read_to_string(base.join("hicolor").join("index.theme")).ok()
            });
            if let Some(text) = text {
                themes.push(Theme {
                    name: "hicolor".into(),
                    dirs: parse_theme_index(&text).0,
                });
            }
        }
        Self {
            bases,
            themes,
            pixmaps,
        }
    }

    /// The file of the icon `name` closest to the wanted size.
    fn find(&self, name: &str) -> Option<PathBuf> {
        if name.starts_with('/') {
            let path = PathBuf::from(name);
            return path.is_file().then_some(path);
        }
        if name.contains('/') {
            return None;
        }
        let name = [".png", ".svg", ".xpm"]
            .iter()
            .find_map(|ext| name.strip_suffix(ext))
            .unwrap_or(name);
        for theme in &self.themes {
            let mut best: Option<(u32, PathBuf)> = None;
            for dir in &theme.dirs {
                let distance = dir.distance(ICON_SIZE);
                if best.as_ref().is_some_and(|(d, _)| *d <= distance) {
                    continue;
                }
                for base in &self.bases {
                    let folder = base.join(&theme.name).join(&dir.path);
                    let found = ["png", "svg"]
                        .iter()
                        .map(|ext| folder.join(format!("{name}.{ext}")))
                        .find(|p| p.is_file());
                    if let Some(found) = found {
                        best = Some((distance, found));
                        break;
                    }
                }
                if best.as_ref().is_some_and(|(d, _)| *d == 0) {
                    break;
                }
            }
            if let Some((_, path)) = best {
                return Some(path);
            }
        }
        self.pixmaps.iter().find_map(|dir| {
            ["png", "svg"]
                .iter()
                .map(|ext| dir.join(format!("{name}.{ext}")))
                .find(|p| p.is_file())
        })
    }
}

/// The icon file rendered or scaled to `ICON_SIZE`, as PNG.
fn render_icon(path: &Path) -> Option<Vec<u8>> {
    use resvg::tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};
    if std::fs::metadata(path).ok()?.len() > MAX_ICON_FILE {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    let size = ICON_SIZE as f32;
    let mut canvas = Pixmap::new(ICON_SIZE, ICON_SIZE)?;
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if extension.eq_ignore_ascii_case("svg") || extension.eq_ignore_ascii_case("svgz") {
        let tree = resvg::usvg::Tree::from_data(&data, &resvg::usvg::Options::default()).ok()?;
        let (w, h) = (tree.size().width(), tree.size().height());
        let scale = size / w.max(h);
        let transform = Transform::from_scale(scale, scale)
            .post_translate((size - w * scale) / 2., (size - h * scale) / 2.);
        resvg::render(&tree, transform, &mut canvas.as_mut());
    } else {
        let image = Pixmap::decode_png(&data).ok()?;
        if image.width() == ICON_SIZE && image.height() == ICON_SIZE {
            return Some(data);
        }
        let (w, h) = (image.width() as f32, image.height() as f32);
        let scale = size / w.max(h);
        let paint = PixmapPaint {
            quality: FilterQuality::Bicubic,
            ..PixmapPaint::default()
        };
        let transform = Transform::from_scale(scale, scale)
            .post_translate((size - w * scale) / 2., (size - h * scale) / 2.);
        canvas.draw_pixmap(0, 0, image.as_ref(), &paint, transform, None);
    }
    canvas.encode_png().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_names_carry_the_app_id() {
        assert_eq!(
            unit_app_ids("app-flatpak-com.google.Chrome-1384282455.scope"),
            ["flatpak-com.google.Chrome", "com.google.Chrome"]
        );
        assert_eq!(
            unit_app_ids("app-com.microsoft.VSCode-86777.scope"),
            ["com.microsoft.VSCode"]
        );
        assert_eq!(
            unit_app_ids(r"app-gnome-FFPWA\x2d01M9W76TM4NJ26E28HPHWB0V2M-5031.scope"),
            [
                "gnome-FFPWA-01M9W76TM4NJ26E28HPHWB0V2M",
                "FFPWA-01M9W76TM4NJ26E28HPHWB0V2M"
            ]
        );
        assert_eq!(
            unit_app_ids("dbus-:1.1-org.gnome.Nautilus@0.service"),
            ["org.gnome.Nautilus"]
        );
        assert_eq!(
            unit_app_ids("app-gnome-org.gnome.Calendar@1234.service"),
            ["gnome-org.gnome.Calendar", "org.gnome.Calendar"]
        );
        assert!(unit_app_ids("gnome-software.service").is_empty());
        assert!(unit_app_ids("session-2.scope").is_empty());
        assert!(unit_app_ids("org.gnome.Shell@user.service").is_empty());
    }

    #[test]
    fn programs_index_skips_launchers_and_prefers_shown_entries() {
        let mut index = DesktopIndex::default();
        index.add(
            "userapp-Firefox-X",
            "[Desktop Entry]\nType=Application\nExec=firefox %u\nNoDisplay=true\nIcon=a\n",
        );
        index.add(
            "firefox",
            "[Desktop Entry]\nType=Application\nExec=firefox %u\nIcon=firefox\n",
        );
        index.add(
            "com.google.Chrome",
            "[Desktop Entry]\nExec=/usr/bin/flatpak run com.google.Chrome\nIcon=com.google.Chrome\n",
        );
        index.add(
            "code",
            "[Desktop Entry]\nExec=\"/usr/share/code/code\" %F\n[Desktop Action new]\nExec=other\n",
        );
        index.add("gone", "[Desktop Entry]\nHidden=true\nExec=gone\nIcon=x\n");
        assert_eq!(index.by_program["firefox"].0, "firefox");
        assert!(!index.by_program.contains_key("flatpak"));
        assert_eq!(index.by_program["code"].0, "code");
        assert!(!index.by_program.contains_key("other"));
        assert!(!index.by_program.contains_key("gone"));
        assert_eq!(
            index.by_id["com.google.chrome"].icon.as_deref(),
            Some("com.google.Chrome")
        );
        assert!(index.by_id["gone"].icon.is_none());
    }

    #[test]
    fn an_app_goes_by_its_own_program_else_not_its_sandbox() {
        let row = |pid: u32, born: i64, name: &str| ProcessRow {
            pid,
            create_time: crate::identity::ProcessBirthMs(born),
            name: name.into(),
            ..Default::default()
        };
        let rows = vec![
            row(10, 1, "bwrap"),
            row(11, 2, "bwrap"),
            row(12, 3, "chrome"),
            row(13, 4, "chrome"),
            row(20, 1, "code"),
            row(21, 5, "code"),
        ];
        // No process runs the entry's program: the first non-sandbox one.
        assert_eq!(
            app_lead(&rows, &[(0, false), (1, false), (2, false), (3, false)]),
            Some(2)
        );
        // The entry's own program wins over an earlier helper.
        assert_eq!(
            app_lead(&rows, &[(4, true), (5, true), (0, false)]),
            Some(4)
        );
        assert_eq!(app_lead(&rows, &[(1, false), (0, false)]), Some(0));
        assert_eq!(app_lead(&rows, &[]), None);
    }

    #[test]
    fn listed_apps_carry_the_menu_name() {
        let mut index = DesktopIndex::default();
        index.add(
            "org.gnome.Nautilus",
            "[Desktop Entry]\nName=Files\nExec=nautilus\nIcon=n\n[Desktop Action w]\nName=New Window\n",
        );
        index.add(
            "handler",
            "[Desktop Entry]\nName=Handler\nExec=h\nNoDisplay=true\nIcon=h\n",
        );
        let app = index.by_id["org.gnome.nautilus"].listed.as_ref().unwrap();
        assert_eq!((&*app.id, &*app.name), ("org.gnome.Nautilus", "Files"));
        assert!(index.by_id["handler"].listed.is_none());
        assert!(index.by_id["handler"].icon.is_some());
    }

    #[test]
    fn theme_lookup_takes_the_closest_size_then_parents() {
        let root = std::env::temp_dir().join(format!("argus-icons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "Child/index.theme",
            "[Icon Theme]\nInherits=hicolor\nDirectories=16/apps,64/apps\n\
             [16/apps]\nSize=16\nType=Fixed\n[64/apps]\nSize=64\nType=Fixed\n",
        );
        write("Child/16/apps/small.png", "");
        write("Child/64/apps/small.png", "");
        write(
            "hicolor/index.theme",
            "[Icon Theme]\nDirectories=scalable/apps\n\
             [scalable/apps]\nSize=16\nMinSize=8\nMaxSize=512\nType=Scalable\n",
        );
        write("hicolor/scalable/apps/only-parent.svg", "");
        write("hicolor/scalable/apps/small.svg", "");
        let theme = IconTheme::load(vec![root.clone()], "Child", vec![root.join("pixmaps")]);
        // 32 px: 16 is 16 away, 64 is 32 away; the child theme wins over
        // a parent's exact match.
        assert_eq!(
            theme.find("small").unwrap(),
            root.join("Child/16/apps/small.png")
        );
        assert_eq!(
            theme.find("only-parent").unwrap(),
            root.join("hicolor/scalable/apps/only-parent.svg")
        );
        assert!(theme.find("missing").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn icons_render_to_the_row_size() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="64"><rect width="128" height="64" fill="red"/></svg>"#;
        let dir = std::env::temp_dir().join(format!("argus-icon-render-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wide.svg");
        std::fs::write(&path, svg).unwrap();
        let png = render_icon(&path).unwrap();
        let image = resvg::tiny_skia::Pixmap::decode_png(&png).unwrap();
        assert_eq!((image.width(), image.height()), (ICON_SIZE, ICON_SIZE));
        // Centered: the top row is empty, the middle row is drawn.
        assert_eq!(image.pixel(16, 0).unwrap().alpha(), 0);
        assert_eq!(image.pixel(16, 16).unwrap().alpha(), 255);
        let small = dir.join("big.png");
        std::fs::write(&small, image.encode_png().unwrap()).unwrap();
        let again = render_icon(&small).unwrap();
        assert_eq!(again, std::fs::read(&small).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
