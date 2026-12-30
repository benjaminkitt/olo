//! Other programs' tray icons (StatusNotifierItem, as KDE and Ayatana
//! define it): Slack's, Discord's, Telegram's, nm-applet's. Deskbar is the
//! session's StatusNotifierWatcher, which items register with, and its
//! host: a worker reads each item's picture, title, tooltip and status,
//! and its menu (`com.canonical.dbusmenu`) ahead of time, so the menu
//! opens within a frame, and follows their changes. Each read runs on a
//! thread of its own, so an app that doesn't answer holds up nothing.
//! Deskbar draws the items in its tray; what is done to one (a click,
//! a menu choice) comes back here as a [`Do`].
//!
//! The same worker hears programs' launcher badges
//! (`com.canonical.Unity.LauncherEntry`'s Update, which Chromium, Electron
//! and Telegram send): an unread count, a progress, a wish for attention,
//! kept per desktop entry until the program leaves the bus.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use olo_kit::RenderImage;
use zbus::{
    blocking::Connection,
    message::{Header, Sequence},
    names::{InterfaceName, MemberName},
    object_server::{DispatchResult2, Interface, SignalEmitter},
    zvariant::{OwnedValue, Value},
};

const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const LAUNCHER: &str = "com.canonical.Unity.LauncherEntry";

/// A program's launcher badge.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Badge {
    /// The desktop entry it is for (`slack`, from `application://slack.desktop`).
    pub app: String,
    /// The count may be active downloads or items waiting for attention.
    pub count: Option<i64>,
    /// Older saved badges don't say which signal supplied their count.
    #[serde(skip_serializing_if = "Option::is_none")]
    download_count: Option<bool>,
    /// How far along what it is doing is (0–1), if it shows that.
    pub progress: Option<f64>,
    pub urgent: bool,
    /// What waits and where, where an Olo app says
    /// (`notifications::WAITS_PROPERTY`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<olo_protocol::notifications::Waits>,
    /// Who sent it (dropped when they leave the bus).
    sender: String,
}

/// What Deskbar shows of other programs.
#[derive(Debug, Clone, Default)]
pub struct Tray {
    pub items: Vec<Item>,
    pub badges: Vec<Badge>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Nothing to say: not shown.
    Passive,
    Active,
    NeedsAttention,
}

/// A picture an item sent, RGBA with its alpha premultiplied.
#[derive(Debug, Clone, PartialEq)]
pub struct Pixmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

/// An entry of an item's menu.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Entry {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub separator: bool,
    /// A checkmark or radio item, and whether it is on.
    pub check: Option<bool>,
    pub icon: Option<String>,
    pub children: Vec<Entry>,
}

/// An opt-in applies to the process that exported the item. An SNI's Id
/// and bus name can both describe a different application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Presentation {
    pub pid: i32,
    pub tray_only: bool,
}

/// A tray icon, as last read.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// Who it is: its bus name and object path, together.
    pub key: String,
    pub title: String,
    /// The program it belongs to (its executable's name, "slack"), to name
    /// it by when it has no title (Electron's have none).
    pub program: String,
    pub tooltip: String,
    pub status: Status,
    pub(super) presentation: Option<Presentation>,
    /// A theme icon's name, or the file it was found as in the item's own
    /// theme folder.
    pub icon: String,
    /// Its pictures, every size it sent (used when there's no icon name,
    /// or it can't be found).
    pub pixmaps: Vec<Pixmap>,
    /// Clicking it opens its menu (it has no action of its own).
    pub item_is_menu: bool,
    /// Its menu's entries, if it has one.
    pub menu: Option<Vec<Entry>>,
    /// Changes when its picture does (textures are kept by it).
    pub serial: u64,
}

/// Where an item is on the screen, in the desktop's coordinates (points,
/// as each display's `position` is given): what `Activate`,
/// `SecondaryActivate` and `ContextMenu` tell the app, so it can open
/// what it shows by its icon. (0, 0) when Deskbar doesn't know.
pub type At = (i32, i32);

/// What was done to an item.
#[derive(Debug, Clone, Copy)]
pub enum Do {
    Activate(At),
    SecondaryActivate(At),
    /// The right button, for an item with no menu of ours to show.
    ContextMenu(At),
    /// Scrolled over it by this much (positive: down).
    Scroll(i32),
    /// Its menu is open (it may update it).
    MenuShown,
    /// Its menu's entry was chosen.
    Chosen(i32),
}

/// The watcher and worker share a registration. Reusing a bus name
/// or an object path creates a new one, even if the old owner is alive.
struct Registration {
    bus: String,
    path: String,
    at: Sequence,
    // An app can register a service from a different connection.
    // GetAll's reply identifies the connection exporting the item.
    owner: OnceLock<String>,
    // A signal can overtake the first reply while the icon is being
    // resolved. Until we know the owner, coalesce these into one check.
    changed_while_opening: AtomicBool,
    // Property replies can arrive out of order across a pair of NewStatus signals.
    reading: AtomicU64,
    menu_reading: AtomicU64,
}

impl Registration {
    fn key(&self) -> String {
        format!("{}{}", self.bus, self.path)
    }

    fn same_item(&self, other: &Self) -> bool {
        self.bus == other.bus && self.path == other.path
    }

    fn accepts(&self, sender: &str) -> bool {
        self.owner.get_or_init(|| sender.to_owned()) == sender
    }

    fn lost(&self, name: &str, old: &str, at: Sequence) -> bool {
        // The same connection may have reclaimed and registered the name.
        if self.at >= at {
            return false;
        }
        match self.owner.get() {
            Some(owner) => owner == old && (name == old || self.bus == name),
            None => self.bus == name,
        }
    }
}

type Items = Arc<olo_sync::Mutex<Vec<Arc<Registration>>>>;

enum Event {
    Registered(Arc<Registration>),
    Gone {
        name: String,
        old: String,
        at: Sequence,
    },
    /// An item (or its menu) changed: the signal's sender and path.
    Changed {
        sender: String,
        path: String,
        menu: bool,
    },
    Disconnected,
    Unavailable {
        registration: Arc<Registration>,
        reading: u64,
    },
    /// An item's properties, read.
    Read {
        registration: Arc<Registration>,
        reading: u64,
        at: Sequence,
        owner: String,
        item: Box<Item>,
        menu_path: Option<String>,
    },
    /// An item's menu, read.
    Menu {
        registration: Arc<Registration>,
        path: String,
        reading: u64,
        entries: Vec<Entry>,
    },
    Do(String, Do),
    Positions(Vec<(String, At)>),
    /// A launcher badge's update: who sent it, its app's URI, what changed.
    Badge {
        at: Sequence,
        sender: String,
        app: String,
        downloads: bool,
        props: HashMap<String, OwnedValue>,
    },
}

/// Deskbar's side: tell the worker what was done to an item.
pub struct Host {
    tx: mpsc::Sender<Event>,
    positions: Vec<(String, At)>,
}

impl Host {
    /// No tray behind it, for a Deskbar with no D-Bus.
    #[cfg(test)]
    pub fn none() -> Host {
        Host { tx: mpsc::channel().0, positions: Vec::new() }
    }

    pub fn send(&self, key: &str, what: Do) {
        let _ = self.tx.send(Event::Do(key.to_owned(), what));
    }

    /// A click in Notifications can come from any display. Use the
    /// main bar's icon and tell the worker only when the layout changes.
    pub fn positions<'a>(&mut self, positions: impl ExactSizeIterator<Item = (&'a str, At)> + Clone) {
        if positions.len() != self.positions.len() || positions.clone().zip(&self.positions).any(|((key, at), (old, point))| key != old.as_str() || at != *point) {
            self.positions = positions.map(|(key, at)| (key.to_owned(), at)).collect();
            let _ = self.tx.send(Event::Positions(self.positions.clone()));
        }
    }
}

/// `org.kde.StatusNotifierWatcher`: where items register.
#[derive(Clone)]
struct Watcher {
    tx: mpsc::Sender<Event>,
    items: Items,
    at: Sequence,
}

impl Watcher {
    fn new(tx: mpsc::Sender<Event>, items: Items) -> Self {
        Self { tx, items, at: Sequence::default() }
    }

    fn record(&self, bus: String, path: String, at: Sequence) -> (Arc<Registration>, bool) {
        let owner = if bus.starts_with(':') { OnceLock::from(bus.clone()) } else { OnceLock::new() };
        let registration = Arc::new(Registration { bus, path, at, owner, changed_while_opening: AtomicBool::new(false), reading: AtomicU64::new(0), menu_reading: AtomicU64::new(0) });
        let mut items = self.items.lock().unwrap();
        if let Some(old) = items.iter_mut().find(|r| r.same_item(&registration)) {
            if old.at < at {
                *old = registration.clone();
            }
            (registration, false)
        } else {
            items.push(registration.clone());
            (registration, true)
        }
    }

    fn announced(&self, key: &str, at: Sequence) {
        let (bus, path) = split_key(key);
        let (registration, _) = self.record(bus, path, at);
        let _ = self.tx.send(Event::Registered(registration));
    }
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    /// `service` is the item's bus name (its object at
    /// `/StatusNotifierItem`), or its object's path on the caller's
    /// connection (Ayatana's).
    async fn register_status_notifier_item(&self, service: String, #[zbus(header)] header: Header<'_>, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        let (bus, path) = if service.starts_with('/') {
            let Some(sender) = header.sender() else { return };
            (sender.to_string(), service)
        } else {
            (service, ITEM_PATH.to_owned())
        };
        let (registration, new) = self.record(bus, path, self.at);
        if new {
            let _ = Self::status_notifier_item_registered(&emitter, &registration.key()).await;
            let _ = self.registered_status_notifier_items_changed(&emitter).await;
        }
        let _ = self.tx.send(Event::Registered(registration));
    }

    async fn register_status_notifier_host(&self, _service: String, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        let _ = Self::status_notifier_host_registered(&emitter).await;
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.lock().unwrap().iter().map(|item| item.key()).collect()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

// The generated interface passes only the header to the method. Keep
// the call's receive position on a copy of the watcher so we can order
// it against NameOwnerChanged on the same connection.
struct OrderedWatcher(Watcher);

#[zbus::export::async_trait::async_trait]
impl Interface for OrderedWatcher {
    fn name() -> InterfaceName<'static> {
        Watcher::name()
    }

    fn spawn_tasks_for_methods(&self) -> bool {
        false
    }

    fn call<'a>(&'a self, server: &'a zbus::ObjectServer, conn: &'a zbus::Connection, msg: &'a zbus::Message, name: MemberName<'a>) -> DispatchResult2<'a> {
        if name.as_str() != "RegisterStatusNotifierItem" {
            return self.0.call(server, conn, msg, name);
        }
        let watcher = Watcher { at: msg.recv_position(), ..self.0.clone() };
        DispatchResult2::Async(Box::pin(async move {
            match watcher.call(server, conn, msg, name) {
                DispatchResult2::Async(reply) => reply.await,
                _ => Err(zbus::fdo::Error::UnknownMethod("RegisterStatusNotifierItem".into())),
            }
        }))
    }

    fn call_mut<'a>(&'a mut self, server: &'a zbus::ObjectServer, conn: &'a zbus::Connection, msg: &'a zbus::Message, name: MemberName<'a>) -> DispatchResult2<'a> {
        self.0.call_mut(server, conn, msg, name)
    }

    async fn get(&self, name: &str, server: &zbus::ObjectServer, conn: &zbus::Connection, header: Option<&Header<'_>>, emitter: &SignalEmitter<'_>) -> Option<zbus::fdo::Result<OwnedValue>> {
        self.0.get(name, server, conn, header, emitter).await
    }

    async fn get_all(&self, server: &zbus::ObjectServer, conn: &zbus::Connection, header: Option<&Header<'_>>, emitter: &SignalEmitter<'_>) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        self.0.get_all(server, conn, header, emitter).await
    }

    async fn set_mut(
        &mut self,
        name: &str,
        value: &Value<'_>,
        server: &zbus::ObjectServer,
        conn: &zbus::Connection,
        header: Option<&Header<'_>>,
        emitter: &SignalEmitter<'_>,
    ) -> Option<zbus::fdo::Result<()>> {
        self.0.set_mut(name, value, server, conn, header, emitter).await
    }

    fn introspect_to_writer(&self, writer: &mut dyn std::fmt::Write, level: usize) {
        self.0.introspect_to_writer(writer, level);
    }
}

/// Be the session's watcher and host (on `address`, a test's bus, or the
/// session's), telling `changed` the items each time they change. The bus
/// is reached on the worker, so a slow one holds up nothing.
pub fn start(address: Option<String>, changed: impl Fn(Tray) + Send + 'static) -> Host {
    let (tx, rx) = mpsc::channel();
    let host = Host { tx: tx.clone(), positions: Vec::new() };
    let _ = std::thread::Builder::new().name("tray-host".into()).spawn(move || {
        let items = Arc::new(olo_sync::Mutex::new(Vec::new()));
        let builder = match &address {
            Some(a) => zbus::blocking::connection::Builder::address(a.as_str()),
            None => zbus::blocking::connection::Builder::session(),
        };
        let watcher = Watcher::new(tx.clone(), items.clone());
        let conn = match builder.and_then(|b| b.serve_at(WATCHER_PATH, OrderedWatcher(watcher.clone()))).and_then(|b| b.build()) {
            Ok(c) => c,
            Err(e) => return tracing::warn!("tray: no D-Bus for other programs' tray icons: {e}"),
        };
        let host = format!("org.kde.StatusNotifierHost-{}", std::process::id());
        let _ = conn.request_name(host.as_str());
        let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
        match conn.request_name_with_flags(WATCHER, flags) {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner) => {}
            // Another desktop's watcher: be one of its hosts.
            _ => {
                tracing::info!("tray: another StatusNotifierWatcher is running; hosting its items");
                follow_other_watcher(&conn, watcher);
            }
        }
        listen(&conn, &tx);
        run(conn, rx, tx, items, changed, listen_badges);
    });
    host
}

/// Another program is the watcher: take its items, and the ones that
/// register with it from now on.
fn follow_other_watcher(conn: &Connection, watcher: Watcher) {
    // An item can register between the watcher reading its list and
    // sending it. Start listening before asking for that list.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(WATCHER)
        .and_then(|r| r.path(WATCHER_PATH))
        .and_then(|r| r.interface(WATCHER))
        .and_then(|r| r.member("StatusNotifierItemRegistered"));
    if let Ok(signals) = rule.and_then(|r| zbus::blocking::MessageIterator::for_match_rule(r.build(), conn, Some(64))) {
        let listener = watcher.clone();
        let _ = std::thread::Builder::new().name("tray-watcher".into()).spawn(move || {
            for m in signals.flatten() {
                if let Ok(key) = m.body().deserialize::<String>() {
                    listener.announced(&key, m.recv_position());
                }
            }
        });
    }
    let host = format!("org.kde.StatusNotifierHost-{}", std::process::id());
    let _ = conn.call_method(Some(WATCHER), WATCHER_PATH, Some(WATCHER), "RegisterStatusNotifierHost", &(host,));
    if let Ok(reply) = conn.call_method(Some(WATCHER), WATCHER_PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(WATCHER, "RegisteredStatusNotifierItems"))
        && let Ok(value) = reply.body().deserialize::<OwnedValue>()
        && let Ok(keys) = Vec::<String>::try_from(value)
    {
        for key in keys {
            watcher.announced(&key, reply.recv_position());
        }
    }
}

/// A watcher's item key ("bus/path", or a bus name alone) as its bus name
/// and path.
fn split_key(key: &str) -> (String, String) {
    match key.find('/') {
        Some(i) => (key[..i].to_owned(), key[i..].to_owned()),
        None => (key.to_owned(), ITEM_PATH.to_owned()),
    }
}

/// Follow items' and menus' change signals.
fn listen(conn: &Connection, tx: &mpsc::Sender<Event>) {
    for (interface, menu) in [(ITEM, false), (MENU, true)] {
        let Ok(rule) = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(interface).map(|r| r.build()) else { continue };
        let Ok(signals) = zbus::blocking::MessageIterator::for_match_rule(rule, conn, Some(256)) else { continue };
        let tx = tx.clone();
        let _ = std::thread::Builder::new().name("tray-signals".into()).spawn(move || {
            for m in signals.flatten() {
                let h = m.header();
                if let (Some(sender), Some(path)) = (h.sender(), h.path()) {
                    let _ = tx.send(Event::Changed { sender: sender.to_string(), path: path.to_string(), menu });
                }
            }
        });
    }
}

/// Keep one reader for the life of the connection. Retry only the bus
/// calls, so an exit and a directly addressed update stay in wire order.
struct BadgeFeed {
    exits: Option<zbus::MatchRule<'static>>,
    update: zbus::MatchRule<'static>,
}

fn listen_badges(conn: &Connection, tx: mpsc::Sender<Event>) -> zbus::Result<BadgeFeed> {
    let signal = || zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal);
    let gone = signal().sender(DBUS)?.path(DBUS_PATH)?.interface(DBUS)?.member("NameOwnerChanged")?.build();
    let update = signal().interface(LAUNCHER)?.member("Update")?.build();
    let messages = zbus::blocking::MessageIterator::from(conn);
    let (exits, updates) = (gone.clone(), update.clone());
    std::thread::Builder::new().name("tray-badges".into()).spawn(move || {
        for m in messages.flatten() {
            let header = m.header();
            let Some(sender) = header.sender() else { continue };
            if sender.as_str() == DBUS && exits.matches(&m).unwrap_or(false) {
                if let Ok((name, old, _)) = m.body().deserialize::<(String, String, String)>()
                    && !old.is_empty()
                {
                    let _ = tx.send(Event::Gone { name, old, at: m.recv_position() });
                }
            } else if updates.matches(&m).unwrap_or(false)
                && let Ok((app, props)) = m.body().deserialize::<(String, HashMap<String, OwnedValue>)>()
            {
                // Slack shares Chrome's download path but keeps its own
                // unread count. Other publishers can use these app IDs too.
                let downloads = header.path().is_some_and(|path| match path.as_str() {
                    "/com/olodesktop/chrome/downloads" => badge_app(&app).eq_ignore_ascii_case("google-chrome"),
                    "/com/olodesktop/browser/downloads" => badge_app(&app).eq_ignore_ascii_case("olo-browser"),
                    _ => false,
                });
                let _ = tx.send(Event::Badge { at: m.recv_position(), sender: sender.to_string(), app, downloads, props });
            }
        }
        let _ = tx.send(Event::Disconnected);
    })?;
    Ok(BadgeFeed { exits: Some(gone), update })
}

impl BadgeFeed {
    /// Install the exit match once. A failed Update subscription needs
    /// another snapshot because senders can disappear between attempts.
    fn snapshot(&mut self, conn: &Connection) -> zbus::Result<(Sequence, HashSet<String>)> {
        let dbus = zbus::blocking::fdo::DBusProxy::new(conn)?;
        if let Some(rule) = &self.exits {
            dbus.add_match_rule(rule.clone())?;
            self.exits = None;
        }
        let reply = conn.call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "ListNames", &())?;
        let names: Vec<String> = reply.body().deserialize()?;
        Ok((reply.recv_position(), names.into_iter().filter(|name| name.starts_with(':')).collect()))
    }

    fn subscribe(&self, conn: &Connection) -> zbus::Result<()> {
        zbus::blocking::fdo::DBusProxy::new(conn)?.add_match_rule(self.update.clone())?;
        Ok(())
    }
}

/// What the worker knows of an item.
struct Known {
    item: Item,
    registration: Arc<Registration>,
    /// The unique bus name that answered GetAll.
    owner: String,
    menu_path: Option<String>,
    recheck_presentation: bool,
}

/// Where the badges are kept from one Deskbar to the next (it starts
/// again at every upgrade and reload): programs say theirs once, when it
/// changes, so a Deskbar that forgot them showed nothing waiting until
/// each app next had news (its row's red dot gone, and what waits in
/// apps with it: found 2026-11-18). The runtime folder's: a login's own.
fn badges_path() -> std::path::PathBuf {
    olo_xdg::state_runtime_dir().join(format!("badges-{}.json", olo_xdg::display_name()))
}

/// Keep the desktop entry's spelling for lookup. Older versions stored
/// separate badges for spellings that match the same Deskbar row.
fn badge_app(uri: &str) -> &str {
    let mut app = uri.trim();
    while let Some((scheme, id)) = app.split_once("://")
        && scheme.eq_ignore_ascii_case("application")
    {
        app = id.trim();
    }
    while let Some((id, ext)) = app.rsplit_once('.')
        && ext.eq_ignore_ascii_case("desktop")
    {
        app = id.trim();
    }
    app
}

impl Badge {
    /// Keep the old Browser rule for badges restored from an earlier
    /// Deskbar. New download counts stay quiet even without a known size.
    pub fn unread_count(&self) -> Option<i64> {
        let downloads = self.download_count.unwrap_or_else(|| self.app == "olo-browser" && self.progress.is_some());
        self.count.filter(|_| !downloads || !self.waits.is_empty())
    }

    fn active(&self) -> bool {
        self.count.is_some_and(|n| n > 0) || self.progress.is_some() || self.urgent
    }
}

// A replacement bus can assign the same unique name to another app.
fn save_badges(bus: &str, badges: &[Badge]) {
    olo_kit::store::save_bytes(badges_path(), serde_json::to_vec(&(bus, badges)).unwrap_or_default());
}

/// The first active badge from a live sender owns the row. Save any
/// cleanup now so a later restart cannot bring back a discarded owner.
fn kept_badges(bus: &str, live: &HashSet<String>) -> Vec<Badge> {
    let Some((saved_bus, mut kept)): Option<(String, Vec<Badge>)> = olo_kit::store::load(&badges_path()) else { return Vec::new() };
    if saved_bus != bus {
        save_badges(bus, &[]);
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut changed = false;
    kept.retain_mut(|b| {
        let app = badge_app(&b.app);
        if app.is_empty() || !b.active() || !live.contains(&b.sender) || !seen.insert(app.to_ascii_lowercase()) {
            changed = true;
            return false;
        }
        if app != b.app {
            b.app = app.to_owned();
            changed = true;
        }
        true
    });
    if changed {
        save_badges(bus, &kept);
    }
    kept
}

/// A retry can finish before the worker receives an earlier signal or
/// property reply. ListNames confirms which connections are still live.
/// It has no counts, so only the first list sets a cutoff for badges.
struct Owners {
    first: Sequence,
    latest: Sequence,
    names: HashSet<String>,
}

impl Owners {
    fn live(&self, sender: &str, at: Sequence) -> bool {
        at > self.latest || self.names.contains(sender)
    }
}

/// Retire the registration that lost its owner. The watcher may
/// already have replaced it while GetAll or the exit was in flight.
fn retire(conn: &Connection, items: &Items, known: &mut Vec<Known>, lost: impl Fn(&Registration) -> bool) -> bool {
    let mut gone = Vec::new();
    items.lock().unwrap().retain(|r| {
        if !lost(r) {
            return true;
        }
        gone.push(r.key());
        false
    });
    if !gone.is_empty() {
        unregistered(conn, &gone);
    }
    let before = known.len();
    known.retain(|k| !lost(&k.registration));
    known.len() != before
}

fn run(
    conn: Connection,
    rx: mpsc::Receiver<Event>,
    tx: mpsc::Sender<Event>,
    registered: Items,
    changed: impl Fn(Tray),
    mut listen: impl FnMut(&Connection, mpsc::Sender<Event>) -> zbus::Result<BadgeFeed>,
) {
    let mut known: Vec<Known> = Vec::new();
    let bus = conn.server_guid();
    let mut feed: Option<BadgeFeed> = None;
    let mut retry = Some(Instant::now());
    let mut delay = Duration::from_secs(1);
    let mut owners: Option<Owners> = None;
    let mut badges = Vec::new();
    let current = |registration: &Arc<Registration>| registered.lock().unwrap().iter().any(|item| Arc::ptr_eq(item, registration));
    let mut serial = 0u64;
    // What apps say is waiting in them (a count, or urgency), told to the
    // notification service too, which keeps it with their notifications
    // (`Attention::path`, written as it changes; at the start, what a
    // Deskbar before this one knew of the programs still running).
    let mut waiting = None;
    let mut positions = Vec::new();
    let mut tell_waiting = |badges: &[Badge], known: &[Known], positions: &[(String, At)]| {
        use olo_protocol::notifications::{Attention, BadgeOwner, WaitingTray};
        let now: Vec<Attention> = badges
            .iter()
            .filter_map(|b| {
                let count = b.unread_count().unwrap_or(0).max(0) as u64;
                if count == 0 && !b.urgent {
                    return None;
                }
                // Only GetAll's actual sender can activate this item. Its
                // registered service name may already have changed hands.
                let owner = Some(BadgeOwner { bus: bus.to_owned(), sender: b.sender.clone() });
                let tray = known
                    .iter()
                    .find(|k| k.owner == b.sender && current(&k.registration))
                    .map(|k| WaitingTray { path: k.registration.path.clone(), at: positions.iter().find(|(key, _)| *key == k.item.key).map_or((0, 0), |(_, at)| *at) });
                Some(Attention { app: b.app.clone(), count, urgent: b.urgent, waits: b.waits.clone(), owner, tray })
            })
            .collect();
        if waiting.as_ref() != Some(&now) {
            olo_kit::store::save_bytes(Attention::path(), serde_json::to_vec(&now).unwrap_or_default());
            waiting = Some(now);
        }
    };
    let mut shown = Vec::new();
    let mut publish = |known: &[Known], badges: &[Badge], icons_changed: bool| {
        if !icons_changed && shown == badges {
            return;
        }
        shown = badges.to_vec();
        changed(Tray { items: known.iter().map(|k| k.item.clone()).collect(), badges: badges.to_vec() });
    };
    loop {
        // Keep serving icons and direct updates between attempts.
        // Once subscribed the worker sleeps until the next event.
        if retry.is_some_and(|at| at <= Instant::now()) {
            let result = (|| {
                let feed = match &mut feed {
                    Some(feed) => feed,
                    slot @ None => slot.insert(listen(&conn, tx.clone())?),
                };
                let (at, live) = feed.snapshot(&conn)?;
                let first = owners.is_none();
                let cutoff = owners.as_ref().map_or(at, |list| list.first);
                let list = owners.insert(Owners { first: cutoff, latest: at, names: live });
                let icons_changed = retire(&conn, &registered, &mut known, |r| r.owner.get().is_some_and(|o| !list.live(o, r.at)));
                let live = &list.names;
                if first {
                    badges = kept_badges(bus, live);
                } else {
                    // ListNames has no counts. Keep the first cutoff and
                    // any direct changes received since that reply.
                    let count = badges.len();
                    badges.retain(|b| live.contains(&b.sender));
                    if badges.len() != count {
                        save_badges(bus, &badges);
                    }
                }
                tell_waiting(&badges, &known, &positions);
                // Show what the live senders already reported even if
                // the bus refuses the match for future updates.
                publish(&known, &badges, icons_changed);
                let subscribed = feed.subscribe(&conn);
                if first {
                    for k in &known {
                        if k.recheck_presentation && live.contains(&k.owner) && current(&k.registration) {
                            read(&conn, &tx, k.registration.clone(), false);
                        }
                    }
                }
                subscribed
            })();
            retry = result.err().map(|e| {
                if owners.is_none() {
                    // No sender has been confirmed yet. Clear stale rows
                    // in Notifications but keep the cache for the retry.
                    tell_waiting(&badges, &known, &positions);
                }
                tracing::warn!("tray: cannot follow launcher badges and exits, retrying in {delay:?}: {e}");
                let retry = Instant::now() + delay;
                delay = (delay * 2).min(Duration::from_secs(30));
                retry
            });
            continue;
        }
        let event = if let Some(at) = retry {
            match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let Ok(event) = rx.recv() else { break };
            event
        };
        match event {
            Event::Registered(registration) => {
                if current(&registration) {
                    // A replacement may be a different process, even if
                    // the previous exporter is still connected.
                    if let Some(k) = known.iter_mut().find(|k| k.registration.same_item(&registration)) {
                        if k.item.presentation.take().is_some() {
                            publish(&known, &badges, true);
                        }
                        tell_waiting(&badges, &known, &positions);
                    }
                    read(&conn, &tx, registration, false);
                }
            }
            Event::Disconnected => {
                if !known.is_empty() {
                    publish(&[], &badges, true);
                }
                break;
            }
            Event::Unavailable { registration, reading } => {
                if registration.reading.load(Ordering::Relaxed) == reading
                    && let Some(k) = known.iter_mut().find(|k| Arc::ptr_eq(&k.registration, &registration))
                    && k.item.presentation.take().is_some()
                {
                    publish(&known, &badges, true);
                }
            }
            Event::Read { registration, reading, at, owner, mut item, menu_path } => {
                if !current(&registration) || registration.reading.load(Ordering::Relaxed) != reading || !registration.accepts(&owner) {
                    continue;
                }
                if let Some(list) = &owners
                    && !list.live(&owner, at)
                {
                    if retire(&conn, &registered, &mut known, |r| r.lost(&owner, &owner, list.latest)) {
                        tell_waiting(&badges, &known, &positions);
                        publish(&known, &badges, true);
                    }
                    continue;
                }
                // Until the exit watch starts, the PID can outlive its bus owner.
                // Keep the ordinary icon and verify the owner again after ListNames,
                // including when the earlier GetAll reply reaches us late.
                if registration.changed_while_opening.swap(false, Ordering::Relaxed) || item.presentation.is_some() && owners.as_ref().is_some_and(|list| at <= list.first) {
                    read(&conn, &tx, registration, false);
                    continue;
                }
                let recheck_presentation = owners.is_none() && item.presentation.take().is_some();
                serial += 1;
                item.serial = serial;
                if let Some(menu) = &menu_path {
                    read_menu(&conn, &tx, owner.clone(), menu.clone(), registration.clone());
                }
                let mut new = Known { item: *item, registration, owner, menu_path, recheck_presentation };
                let new_registration;
                if let Some(k) = known.iter_mut().find(|k| k.item.key == new.item.key) {
                    new_registration = !Arc::ptr_eq(&k.registration, &new.registration);
                    if k.owner == new.owner && k.menu_path == new.menu_path {
                        new.item.menu = k.item.menu.take();
                    }
                    if k.item.icon == new.item.icon && k.item.pixmaps == new.item.pixmaps {
                        new.item.serial = k.item.serial;
                    }
                    *k = new;
                } else {
                    new_registration = true;
                    known.push(new);
                }
                if new_registration {
                    tell_waiting(&badges, &known, &positions);
                }
                publish(&known, &badges, true);
            }
            Event::Menu { registration, path, reading, entries } => {
                if current(&registration)
                    && registration.menu_reading.load(Ordering::Relaxed) == reading
                    && let Some(k) = known.iter_mut().find(|k| Arc::ptr_eq(&k.registration, &registration))
                    && k.menu_path.as_ref() == Some(&path)
                {
                    k.item.menu = Some(entries);
                    publish(&known, &badges, true);
                }
            }
            Event::Badge { at, sender, app, downloads, props } => {
                if owners.as_ref().is_some_and(|list| at > list.first && list.live(&sender, at)) && receive_badge(&mut badges, sender, &app, downloads, &props) {
                    save_badges(bus, &badges);
                    tell_waiting(&badges, &known, &positions);
                    publish(&known, &badges, false);
                }
            }
            Event::Changed { sender, path, menu } => {
                // A process can change its preference while the first
                // GetAll is still resolving the icon.
                if !menu && !known.iter().any(|k| k.owner == sender && k.registration.path == path) {
                    let mut opening = Vec::new();
                    for r in registered.lock().unwrap().iter().filter(|r| r.path == path) {
                        match r.owner.get() {
                            Some(owner) if owner == &sender => opening.push(r.clone()),
                            None => r.changed_while_opening.store(true, Ordering::Relaxed),
                            _ => {}
                        }
                    }
                    for registration in opening {
                        read(&conn, &tx, registration, false);
                    }
                }
                for k in known.iter().filter(|k| k.owner == sender) {
                    let expected = if menu { k.menu_path.as_deref() } else { Some(k.registration.path.as_str()) };
                    if expected != Some(path.as_str()) {
                        continue;
                    }
                    let live = registered.lock().unwrap().iter().find(|r| r.same_item(&k.registration) && r.owner.get().is_none_or(|o| *o == sender)).cloned();
                    let Some(registration) = live else { continue };
                    if menu && Arc::ptr_eq(&k.registration, &registration) {
                        read_menu(&conn, &tx, k.owner.clone(), path.clone(), registration);
                    } else {
                        // If a repeat registration failed its first read,
                        // get the current properties and menu together.
                        read(&conn, &tx, registration, k.item.presentation.is_some());
                    }
                }
            }
            Event::Gone { name, old, at } => {
                let icons_changed = retire(&conn, &registered, &mut known, |r| r.lost(&name, &old, at));
                let badges_changed = remove_badges(&mut badges, &name);
                if badges_changed {
                    save_badges(bus, &badges);
                }
                if icons_changed || badges_changed {
                    tell_waiting(&badges, &known, &positions);
                    publish(&known, &badges, icons_changed);
                }
            }
            Event::Positions(points) => {
                positions = points;
                tell_waiting(&badges, &known, &positions);
            }
            Event::Do(key, what) => {
                if let Some(k) = known.iter().find(|k| k.item.key == key) {
                    act(&conn, k, what, &tx);
                }
            }
        }
    }
}

/// A desktop entry identifies a row. Only the connection that posted an
/// active badge may change it or the waiting items it contains.
fn receive_badge(badges: &mut Vec<Badge>, sender: String, app: &str, downloads: bool, props: &HashMap<String, OwnedValue>) -> bool {
    let app = badge_app(app);
    if app.is_empty() || !sender.starts_with(':') {
        return false;
    }
    if let Some(i) = badges.iter().position(|b| b.app.eq_ignore_ascii_case(app)) {
        if badges[i].sender != sender {
            return false;
        }
        let before = badges[i].clone();
        update_badge(&mut badges[i], downloads, props);
        if badges[i] == before {
            return false;
        }
        if !badges[i].active() {
            badges.remove(i);
        }
    } else {
        let mut b = Badge { app: app.to_owned(), sender, ..Default::default() };
        update_badge(&mut b, downloads, props);
        if !b.active() {
            return false;
        }
        badges.push(b);
    }
    true
}

fn remove_badges(badges: &mut Vec<Badge>, sender: &str) -> bool {
    let before = badges.len();
    badges.retain(|b| b.sender != sender);
    badges.len() != before
}

/// Apply a launcher Update's properties to `b`: each only changes what it
/// names (`count` with `count-visible`, `progress` with
/// `progress-visible`, `urgent`, an Olo app's what-waits-where).
fn update_badge(b: &mut Badge, downloads: bool, props: &HashMap<String, OwnedValue>) {
    let get = |key: &str| props.get(key).and_then(|v| v.try_clone().ok());
    let visible = |key: &str| get(key).and_then(|v| bool::try_from(v).ok());
    let count = get("count").and_then(|v| i64::try_from(v.try_clone().ok()?).ok().or_else(|| i32::try_from(v).ok().map(i64::from)));
    let progress = get("progress").and_then(|v| f64::try_from(v).ok());
    // A count or progress kept from before stays unless it is hidden.
    let shown_count = visible("count-visible").unwrap_or(b.count.is_some() || count.is_some());
    b.count = if shown_count { count.or(b.count).filter(|n| *n > 0) } else { None };
    if count.is_some() {
        b.download_count = Some(downloads);
    }
    let shown_progress = visible("progress-visible").unwrap_or(b.progress.is_some() || progress.is_some());
    b.progress = if shown_progress { progress.or(b.progress).map(|p| p.clamp(0.0, 1.0)) } else { None };
    if let Some(u) = visible("urgent") {
        b.urgent = u;
    }
    if let Some(w) = get(olo_protocol::notifications::WAITS_PROPERTY).and_then(|v| String::try_from(v).ok()) {
        b.waits = serde_json::from_str(&w).unwrap_or_default();
    }
}

/// Tell the bus `keys` are gone (the watcher's signal and property).
fn unregistered(conn: &Connection, keys: &[String]) {
    let Ok(watcher) = conn.object_server().interface::<_, OrderedWatcher>(WATCHER_PATH) else { return };
    let emitter = watcher.signal_emitter().clone();
    for key in keys {
        let _ = zbus::block_on(Watcher::status_notifier_item_unregistered(&emitter, key));
    }
    let _ = zbus::block_on(watcher.get().0.registered_status_notifier_items_changed(&emitter));
}

/// Do `what` to item `k`, on a thread of its own (the app may be slow to
/// answer).
fn act(conn: &Connection, k: &Known, what: Do, tx: &mpsc::Sender<Event>) {
    let fallback = (matches!(what, Do::Activate(_)) && k.item.presentation.is_some_and(|p| p.tray_only))
        .then(|| (tx.clone(), Event::Unavailable { registration: k.registration.clone(), reading: k.registration.reading.load(Ordering::Relaxed) }));
    let (conn, bus, path, menu) = (conn.clone(), k.owner.clone(), k.registration.path.clone(), k.menu_path.clone());
    let _ = std::thread::Builder::new().name("tray-act".into()).spawn(move || {
        let r = match what {
            Do::Activate(at) => conn.call_method(Some(bus.as_str()), path.as_str(), Some(ITEM), "Activate", &at).map(drop),
            Do::SecondaryActivate(at) => conn.call_method(Some(bus.as_str()), path.as_str(), Some(ITEM), "SecondaryActivate", &at).map(drop),
            Do::ContextMenu(at) => conn.call_method(Some(bus.as_str()), path.as_str(), Some(ITEM), "ContextMenu", &at).map(drop),
            Do::Scroll(delta) => conn.call_method(Some(bus.as_str()), path.as_str(), Some(ITEM), "Scroll", &(delta, "vertical")).map(drop),
            Do::MenuShown => match &menu {
                Some(m) => conn.call_method(Some(bus.as_str()), m.as_str(), Some(MENU), "AboutToShow", &(0i32,)).map(drop),
                None => Ok(()),
            },
            Do::Chosen(id) => match &menu {
                Some(m) => {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as u32);
                    conn.call_method(Some(bus.as_str()), m.as_str(), Some(MENU), "Event", &(id, "clicked", Value::from(0i32), now)).map(drop)
                }
                None => Ok(()),
            },
        };
        if let Err(e) = r {
            tracing::debug!("tray: {bus}{path}: {what:?}: {e}");
            if let Some((tx, event)) = fallback {
                let _ = tx.send(event);
            }
        }
    });
}

fn string(props: &HashMap<String, OwnedValue>, key: &str) -> String {
    props.get(key).and_then(|v| String::try_from(v.try_clone().ok()?).ok()).unwrap_or_default()
}

/// Pictures as an item sends them (ARGB32 in network byte order), as
/// premultiplied RGBA.
pub fn pixmaps(raw: Vec<(i32, i32, Vec<u8>)>) -> Vec<Pixmap> {
    raw.into_iter()
        .filter(|(w, h, data)| *w > 0 && *h > 0 && data.len() >= (*w as usize) * (*h as usize) * 4)
        .map(|(w, h, data)| {
            let mut rgba = Vec::with_capacity(data.len());
            for px in data.chunks_exact(4).take((w * h) as usize) {
                let (a, r, g, b) = (px[0] as u32, px[1] as u32, px[2] as u32, px[3] as u32);
                // (Sent straight; premultiplied for drawing and scaling.)
                rgba.extend_from_slice(&[(r * a / 255) as u8, (g * a / 255) as u8, (b * a / 255) as u8, a as u8]);
            }
            Pixmap { width: w as u32, height: h as u32, rgba: Arc::new(rgba) }
        })
        .collect()
}

fn pixmaps_of(props: &HashMap<String, OwnedValue>, key: &str) -> Vec<Pixmap> {
    pixmaps(props.get(key).and_then(|v| <Vec<(i32, i32, Vec<u8>)>>::try_from(v.try_clone().ok()?).ok()).unwrap_or_default())
}

/// An icon name in the item's own theme folder, as a file (largest first).
fn in_theme_path(dir: &str, name: &str) -> Option<String> {
    if dir.is_empty() || name.is_empty() || name.starts_with('/') {
        return None;
    }
    let mut found: Vec<(u32, std::path::PathBuf)> = Vec::new();
    for ext in ["svg", "png"] {
        let flat = std::path::Path::new(dir).join(format!("{name}.{ext}"));
        if flat.is_file() {
            found.push((if ext == "svg" { 1024 } else { 0 }, flat));
        }
    }
    for theme in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        for size in std::fs::read_dir(theme.path()).into_iter().flatten().flatten() {
            let px = size.file_name().to_string_lossy().split('x').next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(if size.file_name() == "scalable" { 1024 } else { 0 });
            for kind in std::fs::read_dir(size.path()).into_iter().flatten().flatten() {
                for ext in ["svg", "png"] {
                    let f = kind.path().join(format!("{name}.{ext}"));
                    if f.is_file() {
                        found.push((px, f));
                    }
                }
            }
        }
    }
    found.into_iter().max_by_key(|(px, _)| *px).map(|(_, f)| f.display().to_string())
}

/// What an item's properties say.
fn item_of(key: String, props: &HashMap<String, OwnedValue>) -> (Item, Option<String>) {
    let status = match string(props, "Status").as_str() {
        "Passive" => Status::Passive,
        "NeedsAttention" => Status::NeedsAttention,
        _ => Status::Active,
    };
    let attention = status == Status::NeedsAttention;
    let (mut name, mut pix) = (string(props, "IconName"), pixmaps_of(props, "IconPixmap"));
    if attention {
        let (an, ap) = (string(props, "AttentionIconName"), pixmaps_of(props, "AttentionIconPixmap"));
        if !an.is_empty() || !ap.is_empty() {
            (name, pix) = (an, ap);
        }
    }
    let theme_path = string(props, "IconThemePath");
    let icon = if props.contains_key("XOloDeskbarMode") { if safe_icon(&name) { name } else { String::new() } } else { in_theme_path(&theme_path, &name).unwrap_or(name) };
    let tooltip = props
        .get("ToolTip")
        .and_then(|v| <(String, Vec<(i32, i32, Vec<u8>)>, String, String)>::try_from(v.try_clone().ok()?).ok())
        .map(|(_, _, title, body)| {
            let body = strip_markup(&body);
            [title, body].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
        })
        .unwrap_or_default();
    let title = string(props, "Title");
    let menu = props.get("Menu").and_then(|v| zbus::zvariant::OwnedObjectPath::try_from(v.try_clone().ok()?).ok()).map(|p| p.to_string()).filter(|p| p != "/");
    let item_is_menu = props.get("ItemIsMenu").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
    (Item { key, title, program: String::new(), tooltip, status, presentation: None, icon, pixmaps: pix, item_is_menu, menu: None, serial: 0 }, menu)
}

/// Text with its markup (`<b>`, `<br/>`, `&amp;`) taken out.
fn strip_markup(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").trim().to_owned()
}

fn safe_icon(name: &str) -> bool {
    (1..=128).contains(&name.len()) && name.as_bytes()[0].is_ascii_alphanumeric() && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) && !name.contains("..")
}

/// Use the original status. For ordinary items item_of accepts an unknown
/// status as Active, but that must never remove a window's only row.
fn presentation(props: &HashMap<String, OwnedValue>, pid: u32, icon: &str, installed: impl FnOnce(&str) -> bool) -> Option<Presentation> {
    let text = |key: &str| <&str>::try_from(props.get(key)?).ok();
    let tray_only = match (text("XOloDeskbarMode")?, text("Status")?) {
        ("app", "Passive") | ("both", "Active") => false,
        ("tray", "Active") => true,
        _ => return None,
    };
    let pid = i32::try_from(pid).ok().filter(|&id| id > 0)?;
    if !safe_icon(icon)
        || text("IconName")? != icon
        || props.contains_key("IconThemePath") && text("IconThemePath")? != ""
        || tray_only && (text("Title")?.trim().is_empty() || props.get("ItemIsMenu").is_some_and(|v| bool::try_from(v).ok() != Some(false)))
        || !installed(icon)
    {
        return None;
    }
    Some(Presentation { pid, tray_only })
}

/// Read an item's properties and resolve its installed icon off the UI thread.
fn read(conn: &Connection, tx: &mpsc::Sender<Event>, registration: Arc<Registration>, was_presented: bool) {
    let reading = registration.reading.fetch_add(1, Ordering::Relaxed) + 1;
    let (conn, tx) = (conn.clone(), tx.clone());
    let _ = std::thread::Builder::new().name("tray-read".into()).spawn(move || {
        let event = match read_item(&conn, &registration) {
            Some((at, owner, item, menu_path)) => Event::Read { registration, reading, at, owner, item: Box::new(item), menu_path },
            None if was_presented => Event::Unavailable { registration, reading },
            None => return,
        };
        let _ = tx.send(event);
    });
}

fn read_item(conn: &Connection, registration: &Registration) -> Option<(Sequence, String, Item, Option<String>)> {
    let (bus, path) = (&registration.bus, &registration.path);
    let reply =
        conn.call_method(Some(bus.as_str()), path.as_str(), Some("org.freedesktop.DBus.Properties"), "GetAll", &(ITEM,)).inspect_err(|e| tracing::debug!("tray: can't read {bus}{path}: {e}")).ok()?;
    let props = reply.body().deserialize::<HashMap<String, OwnedValue>>().ok()?;
    // GetNameOwner after GetAll could already name a different app.
    let owner = reply.header().sender()?.to_string();
    let (mut item, menu_path) = item_of(format!("{bus}{path}"), &props);
    if let Ok(pid) = conn.call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "GetConnectionUnixProcessID", &(owner.as_str(),)).and_then(|m| m.body().deserialize::<u32>()) {
        item.program = std::fs::read_link(format!("/proc/{pid}/exe")).ok().and_then(|exe| Some(exe.file_name()?.to_string_lossy().into_owned())).unwrap_or_default();
        item.presentation = presentation(&props, pid, &item.icon, |name| olo_xdg::load_icon(name, 16).is_some_and(|i| i.rgba.chunks_exact(4).any(|pixel| pixel[3] != 0)));
    }
    if item.title.is_empty() && item.program.is_empty() {
        item.title = string(&props, "Id");
    }
    Some((reply.recv_position(), owner, item, menu_path))
}

/// Read an item's menu, on a thread of its own.
fn read_menu(conn: &Connection, tx: &mpsc::Sender<Event>, bus: String, menu: String, registration: Arc<Registration>) {
    let reading = registration.menu_reading.fetch_add(1, Ordering::Relaxed) + 1;
    let (conn, tx) = (conn.clone(), tx.clone());
    let _ = std::thread::Builder::new().name("tray-menu".into()).spawn(move || {
        type Node = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
        let layout = conn.call_method(Some(bus.as_str()), menu.as_str(), Some(MENU), "GetLayout", &(0i32, -1i32, Vec::<String>::new())).and_then(|m| m.body().deserialize::<(u32, Node)>());
        match layout {
            Ok((_, (_, _, children))) => {
                let entries = children.iter().filter_map(|c| entry(c)).collect();
                let _ = tx.send(Event::Menu { registration, path: menu, reading, entries });
            }
            Err(e) => tracing::debug!("tray: can't read {bus}{menu}: {e}"),
        }
    });
}

/// A menu entry from its layout node (`(ia{sv}av)`, in a variant); None
/// for one that isn't shown.
fn entry(v: &Value) -> Option<Entry> {
    let v = match v {
        Value::Value(inner) => inner.as_ref(),
        v => v,
    };
    let Value::Structure(s) = v else { return None };
    let fields = s.fields();
    let Some(Value::I32(id)) = fields.first() else { return None };
    // (Nested in the layout, each value is still in its variant.)
    let unwrap = |mut v: &Value| -> Option<OwnedValue> {
        while let Value::Value(inner) = v {
            v = inner;
        }
        OwnedValue::try_from(v.try_clone().ok()?).ok()
    };
    let props: HashMap<String, OwnedValue> = match fields.get(1) {
        Some(Value::Dict(d)) => d.iter().filter_map(|(k, v)| Some((String::try_from(k.try_clone().ok()?).ok()?, unwrap(v)?))).collect(),
        _ => HashMap::new(),
    };
    let flag = |key: &str, default: bool| props.get(key).and_then(|v| bool::try_from(v).ok()).unwrap_or(default);
    if !flag("visible", true) {
        return None;
    }
    let children = match fields.get(2) {
        Some(Value::Array(a)) => a.iter().filter_map(entry).collect(),
        _ => Vec::new(),
    };
    let check = match string(&props, "toggle-type").as_str() {
        "checkmark" | "radio" => Some(props.get("toggle-state").and_then(|v| i32::try_from(v).ok()).unwrap_or(0) == 1),
        _ => None,
    };
    Some(Entry {
        id: *id,
        label: mnemonic_free(&string(&props, "label")),
        enabled: flag("enabled", true),
        separator: string(&props, "type") == "separator",
        check,
        icon: Some(string(&props, "icon-name")).filter(|s| !s.is_empty()),
        children,
    })
}

/// A label without its access-key marks (`_Quit`, `Save __As` keeps one).
fn mnemonic_free(label: &str) -> String {
    let mut out = String::new();
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                out.push('_');
                chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The item's picture for `px` device pixels square: the smallest size it
/// sent that is as big (else its biggest), scaled to fit exactly, aspect
/// kept, so it is drawn a texel to a device pixel; as the kit wants it
/// (BGRA, straight alpha). None if it sent none.
pub fn picture(item: &Item, px: u32) -> Option<std::sync::Arc<RenderImage>> {
    let best = item.pixmaps.iter().filter(|p| p.width >= px && p.height >= px).min_by_key(|p| p.width * p.height).or_else(|| item.pixmaps.iter().max_by_key(|p| p.width * p.height))?;
    let k = (px as f32 / best.width as f32).min(px as f32 / best.height as f32);
    let (w, h) = (((best.width as f32 * k).round() as u32).max(1), ((best.height as f32 * k).round() as u32).max(1));
    let mut rgba = if (w, h) == (best.width, best.height) {
        best.rgba.as_ref().clone()
    } else {
        let src = image::RgbaImage::from_raw(best.width, best.height, best.rgba.as_ref().clone())?;
        // (Premultiplied, so edges don't fringe as it shrinks.)
        image::imageops::resize(&src, w, h, image::imageops::FilterType::CatmullRom).into_raw()
    };
    // Straight alpha, blue first.
    for p in rgba.chunks_exact_mut(4) {
        let a = u32::from(p[3]);
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
        p.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(w, h, rgba)?;
    Some(std::sync::Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

/// An item's menu as an Olo menu: each entry's command is `sni:ID`.
pub fn menu(title: &str, entries: &[Entry]) -> olo_kit::Menu {
    let mut m = olo_kit::Menu::new(title.to_owned());
    for e in entries {
        if e.separator {
            // Not first, last or twice in a row.
            if !m.items.is_empty() && !matches!(m.items.last(), Some(olo_kit::MenuItem::Separator)) {
                m = m.separator();
            }
        } else if !e.children.is_empty() {
            m = m.submenu(menu(&e.label, &e.children));
        } else {
            m = m.item(&e.label, format!("sni:{}", e.id)).enabled(e.enabled).checked(e.check == Some(true));
            if let Some(icon) = &e.icon {
                m = m.icon(icon);
            }
        }
    }
    while matches!(m.items.last(), Some(olo_kit::MenuItem::Separator)) {
        m.items.pop();
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_and_labels() {
        // One opaque red pixel and one half-transparent white one, ARGB.
        let p = pixmaps(vec![(2, 1, vec![255, 255, 0, 0, 128, 255, 255, 255]), (0, 0, vec![])]);
        assert_eq!(p.len(), 1);
        assert_eq!(*p[0].rgba, vec![255, 0, 0, 255, 128, 128, 128, 128]);
        assert_eq!(mnemonic_free("_Quit"), "Quit");
        assert_eq!(mnemonic_free("Save __As"), "Save _As");
        assert_eq!(strip_markup("<b>3 unread</b> &amp; more"), "3 unread & more");
        assert_eq!(split_key(":1.45/org/ayatana/NotificationItem/x"), (":1.45".into(), "/org/ayatana/NotificationItem/x".into()));
        assert_eq!(split_key("org.kde.StatusNotifierItem-12-1"), ("org.kde.StatusNotifierItem-12-1".into(), ITEM_PATH.into()));
    }

    fn preference(mode: &str, status: &str, icon: &str) -> HashMap<String, OwnedValue> {
        [("XOloDeskbarMode", mode), ("Status", status), ("IconName", icon), ("Title", "Notes")].into_iter().map(|(k, v)| (k.into(), OwnedValue::try_from(Value::from(v)).unwrap())).collect()
    }

    #[test]
    fn the_team_icon_requires_a_safe_installed_name_and_a_known_publisher() {
        for name in ["rex", "otalk-rex-bright", "otalk-rex-twilight", "otalk-rex-vibe", "otalk-rex-shell", "otalk-rex-spook", "org.example.Edit_2"] {
            for (mode, status) in [("app", "Passive"), ("both", "Active"), ("tray", "Active")] {
                let props = preference(mode, status, name);
                assert_eq!(presentation(&props, 17, name, |n| n == name), Some(Presentation { pid: 17, tray_only: mode == "tray" }));
                assert_eq!(presentation(&props, 17, name, |_| false), None);
            }
        }
        for name in ["", ".", "../rex", "/tmp/rex", "icon/rex", "a..b", "a\\b", "a\0b", "a\nb", "a?b", &"a".repeat(129)] {
            let props = preference("tray", "Active", name);
            assert_eq!(presentation(&props, 17, name, |_| panic!("must reject {name:?} before lookup")), None);
        }
        for (mode, status) in [("tray", ""), ("tray", "Passive"), ("tray", "unknown"), ("other", "Active"), ("app", "Active")] {
            assert_eq!(presentation(&preference(mode, status, "rex"), 17, "rex", |_| true), None);
        }
        let mut props = preference("tray", "Active", "rex");
        assert!(presentation(&props, 0, "rex", |_| true).is_none());
        assert!(presentation(&props, u32::MAX, "rex", |_| true).is_none());
        props.insert("IconThemePath".into(), OwnedValue::try_from(Value::from("/tmp")).unwrap());
        assert!(presentation(&props, 17, "rex", |_| true).is_none());
        props.remove("IconThemePath");
        props.insert("ItemIsMenu".into(), OwnedValue::from(true));
        assert!(presentation(&props, 17, "rex", |_| true).is_none());
        props.remove("ItemIsMenu");
        props.insert("XOloDeskbarMode".into(), OwnedValue::from(true));
        assert!(presentation(&props, 17, "rex", |_| true).is_none());
    }

    #[test]
    fn deskbar_follows_the_get_all_sender_and_falls_back_on_failure_or_exit() {
        private_tray(|| {
            let peer = Peer::start();
            peer.ready();
            let service = "org.example.Notes";
            let answer = |mode: &str, status: &str| peer.answer_preference(mode, status);
            let change = || peer.worker.send(Event::Changed { sender: ":1.5".into(), path: ITEM_PATH.into(), menu: false }).unwrap();
            let next = || peer.trays.recv_timeout(GUARD).unwrap().items.remove(0);
            peer.register(service, ":1.6");
            peer.worker.send(answer("app", "Passive")).unwrap();
            let app = next();
            let pid = std::process::id() as i32;
            assert_eq!(app.status, Status::Passive);
            assert_eq!(app.presentation, Some(Presentation { pid, tray_only: false }));
            change();
            let late = answer("tray", "Active");
            change();
            peer.worker.send(answer("both", "Active")).unwrap();
            assert_eq!(next().presentation, Some(Presentation { pid, tray_only: false }));
            peer.worker.send(late).unwrap();
            change();
            peer.worker.send(answer("tray", "Active")).unwrap();
            let tray = next();
            assert_eq!(tray.presentation, Some(Presentation { pid, tray_only: true }));
            peer.worker.send(Event::Do(tray.key, Do::Activate((0, 0)))).unwrap();
            peer.refuse(peer.call("Activate"));
            peer.worker.send(peer.events.recv_timeout(GUARD).unwrap()).unwrap();
            assert!(next().presentation.is_none());
            change();
            peer.worker.send(answer("tray", "Active")).unwrap();
            assert!(next().presentation.is_some());
            change();
            peer.refuse(peer.call("GetAll"));
            peer.worker.send(peer.events.recv_timeout(GUARD).unwrap()).unwrap();
            assert!(next().presentation.is_none());
            change();
            peer.worker.send(answer("tray", "Active")).unwrap();
            assert!(next().presentation.is_some());
            peer.owner(":1.5", ":1.5", "");
            peer.forward_through_exit(":1.5");
            let rest = peer.finish();
            assert_eq!(rest.len(), 1);
            assert!(rest[0].items.is_empty());
        });
    }

    #[test]
    fn an_item_can_replace_its_row_only_after_deskbar_can_follow_exits() {
        private_tray(|| {
            let peer = Peer::start();
            let add = peer.call("AddMatch");
            // Queue a completed read while the worker is waiting for the exit match.
            let watcher = Watcher::new(mpsc::channel().0, peer.items.clone());
            let (registration, _) = watcher.record(":1.5".into(), ITEM_PATH.into(), Sequence::default());
            let props = preference("tray", "Active", "rex");
            let (mut item, menu_path) = item_of(registration.key(), &props);
            item.presentation = presentation(&props, 17, "rex", |_| true);
            peer.worker.send(Event::Read { registration, reading: 0, at: Sequence::default(), owner: ":1.5".into(), item: Box::new(item), menu_path }).unwrap();
            peer.refuse(add);
            let waiting = peer.trays.recv_timeout(GUARD).unwrap();
            assert_eq!(waiting.items[0].icon, "rex");
            assert!(waiting.items[0].presentation.is_none());

            peer.ready();
            peer.worker.send(peer.answer_preference("tray", "Active")).unwrap();
            let live = peer.trays.recv_timeout(GUARD).unwrap();
            assert_eq!(live.items[0].presentation, Some(Presentation { pid: std::process::id() as i32, tray_only: true }));
            peer.owner(":1.5", ":1.5", "");
            peer.forward_through_exit(":1.5");
            assert!(peer.finish().last().unwrap().items.is_empty());
        });
    }

    #[test]
    fn a_launcher_badge_and_its_waiting_rows_belong_to_one_sender() {
        let props = |count: i64, waits: &'static str| HashMap::from([("count".into(), OwnedValue::from(count)), ("olo-waits".into(), OwnedValue::try_from(Value::from(waits)).unwrap())]);
        let mut badges = Vec::new();
        let uri = "application://notes.desktop";
        receive_badge(&mut badges, ":1.5".into(), uri, false, &props(1, r#"[{"what":"Unread","place":"Inbox","shows":[]}]"#));
        assert_eq!(badges[0].waits.len(), 1);
        let original = badges.clone();
        receive_badge(&mut badges, ":1.6".into(), uri, false, &props(3, "[]"));
        assert_eq!(badges, original, "another sender replaced the badge and its waiting rows");
        receive_badge(&mut badges, ":1.6".into(), "Notes", false, &props(0, "[]"));
        assert_eq!(badges, original, "another sender cleared the badge");
        for app in [" application://notes.desktop ", "application://notes .desktop", "APPLICATION://Notes.DESKTOP"] {
            receive_badge(&mut badges, ":1.6".into(), app, false, &props(2, "[]"));
            assert_eq!(badges, original, "another spelling created a second badge for {app}");
        }
        remove_badges(&mut badges, ":1.6");
        assert_eq!(badges, original, "an unrelated exit cleared the badge");
        receive_badge(&mut badges, ":1.5".into(), uri, false, &props(2, "[]"));
        assert_eq!(badges[0].count, Some(2));
        remove_badges(&mut badges, ":1.5");
        assert!(badges.is_empty());
        receive_badge(&mut badges, ":1.7".into(), uri, false, &props(4, "[]"));
        assert_eq!(badges[0].count, Some(4));
        assert!(badges[0].waits.is_empty());
    }

    const GUARD: std::time::Duration = std::time::Duration::from_secs(30);

    // The worker reads a private socket. Relay its events by hand so a
    // property reply can reach it after the owner has gone.
    struct Peer {
        conn: Connection,
        calls: mpsc::Receiver<zbus::Message>,
        registrations: mpsc::Receiver<Event>,
        events: mpsc::Receiver<Event>,
        worker: mpsc::Sender<Event>,
        trays: mpsc::Receiver<Tray>,
        items: Items,
    }

    impl Peer {
        fn start() -> Self {
            Self::start_with(listen_badges)
        }

        fn start_with(listen: impl FnMut(&Connection, mpsc::Sender<Event>) -> zbus::Result<BadgeFeed> + Send + 'static) -> Self {
            use zbus::blocking::connection::Builder;
            let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
            let (worker, work) = mpsc::channel();
            let (post, events) = mpsc::channel();
            let (register, registrations) = mpsc::channel();
            let (publish, trays) = mpsc::channel();
            let items = Arc::new(olo_sync::Mutex::new(Vec::new()));
            let registered = items.clone();
            std::thread::spawn(move || {
                let watcher = OrderedWatcher(Watcher::new(register, registered.clone()));
                let desk = Builder::async_io_unix_stream(a).p2p().method_timeout(GUARD).serve_at(WATCHER_PATH, watcher).unwrap().build().unwrap();
                run(desk, work, post, registered, |tray| publish.send(tray).unwrap(), listen);
            });
            let messages = Builder::async_io_unix_stream(b).server(zbus::Guid::generate()).unwrap().p2p().build_message_iterator().unwrap();
            let conn = Connection::from(&messages);
            let (send, calls) = mpsc::channel();
            std::thread::spawn(move || {
                for call in messages.flatten() {
                    if call.message_type() == zbus::message::Type::MethodCall && send.send(call).is_err() {
                        break;
                    }
                }
            });
            Peer { conn, calls, registrations, events, worker, trays, items }
        }

        fn call(&self, member: &str) -> zbus::Message {
            let call = self.calls.recv_timeout(GUARD).unwrap_or_else(|e| panic!("waiting for {member}: {e}"));
            assert_eq!(call.header().member().unwrap().as_str(), member);
            call
        }

        fn subscribe(&self, member: &str) {
            let add = self.call("AddMatch");
            assert!(add.body().deserialize::<String>().unwrap().contains(member));
            self.conn.reply(&add.header(), &()).unwrap();
        }

        fn refuse(&self, call: zbus::Message) {
            self.conn.reply_error(&call.header(), "org.freedesktop.DBus.Error.Failed", &"Try again").unwrap();
        }

        fn list(&self, names: &[&str]) {
            self.conn.reply(&self.call("ListNames").header(), &names).unwrap();
        }

        fn ready(&self) {
            self.subscribe("NameOwnerChanged");
            self.list(&[":1.5"]);
            self.subscribe("Update");
        }

        fn owner(&self, name: &str, old: &str, new: &str) {
            let signal = zbus::Message::signal("/org/freedesktop/DBus", DBUS, "NameOwnerChanged").unwrap().sender(DBUS).unwrap().build(&(name, old, new)).unwrap();
            self.conn.send(&signal).unwrap();
        }

        fn badge(&self, count: i64) {
            let body = ("application://notes.desktop", HashMap::from([("count", Value::from(count))]));
            let signal = zbus::Message::signal("/notes", LAUNCHER, "Update").unwrap().sender(":1.5").unwrap().destination(":1.1").unwrap().build(&body).unwrap();
            self.conn.send(&signal).unwrap();
        }

        fn forward_through_exit(&self, name: &str) {
            loop {
                let event = self.events.recv_timeout(GUARD).expect("exit on the tray connection");
                let last = matches!(&event, Event::Gone {name:n,..} if n == name);
                self.worker.send(event).unwrap();
                if last {
                    return;
                }
            }
        }

        fn read(&self, bus: &str) -> Event {
            self.read_as(bus, ":1.5", "Notes")
        }

        fn read_as(&self, bus: &str, sender: &str, title: &str) -> Event {
            self.register(bus, sender);
            self.answer_read(sender, title)
        }

        fn register(&self, bus: &str, sender: &str) {
            let call = zbus::Message::method_call(WATCHER_PATH, "RegisterStatusNotifierItem").unwrap().interface(WATCHER).unwrap().sender(sender).unwrap().build(&bus).unwrap();
            self.conn.send(&call).unwrap();
            self.worker.send(self.registrations.recv_timeout(GUARD).expect("registration")).unwrap();
        }

        fn answer_preference(&self, mode: &str, status: &str) -> Event {
            let get = self.call("GetAll");
            let props = preference(mode, status, "rex");
            self.conn.send(&zbus::Message::method_return(&get.header()).unwrap().sender(":1.5").unwrap().build(&props).unwrap()).unwrap();
            let pid = self.call("GetConnectionUnixProcessID");
            assert_eq!(pid.body().deserialize::<String>().unwrap(), ":1.5");
            self.conn.reply(&pid.header(), &std::process::id()).unwrap();
            self.events.recv_timeout(GUARD).unwrap()
        }

        fn answer_read(&self, sender: &str, title: &str) -> Event {
            self.answer_get(self.call("GetAll"), sender, title, None)
        }

        fn answer_get(&self, get: zbus::Message, sender: &str, title: &str, menu: Option<&str>) -> Event {
            let mut props = HashMap::from([("Title", Value::from(title))]);
            if let Some(path) = menu {
                props.insert("Menu", Value::from(zbus::zvariant::ObjectPath::try_from(path).unwrap()));
            }
            self.conn.send(&zbus::Message::method_return(&get.header()).unwrap().sender(sender).unwrap().build(&props).unwrap()).unwrap();
            self.conn.reply(&self.call("GetConnectionUnixProcessID").header(), &0u32).unwrap();
            self.events.recv_timeout(GUARD).expect("item properties")
        }

        fn answer_layout(&self, path: &str, label: &str) -> Event {
            let get = self.call("GetLayout");
            assert_eq!(get.header().path().unwrap().as_str(), path);
            let props = HashMap::from([("label", Value::from(label))]);
            let child = Value::from((7i32, props, Vec::<Value>::new()));
            let root = (0i32, HashMap::<String, Value>::new(), vec![child]);
            self.conn.reply(&get.header(), &(1u32, root)).unwrap();
            self.events.recv_timeout(GUARD).expect("menu layout")
        }

        fn finish(self) -> Vec<Tray> {
            drop(self.worker);
            let mut out = vec![];
            loop {
                match self.trays.recv_timeout(GUARD) {
                    Ok(tray) => out.push(tray),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(e) => panic!("waiting for the tray to finish: {e}"),
                }
            }
            olo_kit::store::flush();
            out
        }
    }

    fn private_tray(test: impl FnOnce()) {
        let dir = crate::test_dir::new("tray-");
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("XDG_RUNTIME_DIR", dir.path()).env("XDG_CACHE_HOME", dir.path()).env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_none()
        {
            test();
        }
    }

    #[test]
    fn a_restarted_bus_cannot_give_a_saved_badge_to_a_reused_name() {
        private_tray(|| {
            let peer = Peer::start();
            let badge = Badge { app: "notes".into(), count: Some(7), sender: ":1.5".into(), ..Default::default() };
            save_badges(zbus::Guid::generate().as_str(), &[badge]);
            olo_kit::store::flush();
            peer.ready();
            let trays = peer.finish();
            assert!(trays.iter().all(|t| t.badges.is_empty()), "a different app inherited the old badge");
        });
    }

    #[test]
    fn a_direct_clear_after_list_names_precedes_the_next_exit() {
        private_tray(|| {
            let peer = Peer::start();
            let badge = Badge { app: "notes".into(), count: Some(7), sender: ":1.5".into(), ..Default::default() };
            save_badges(peer.conn.server_guid(), &[badge]);
            olo_kit::store::flush();
            peer.subscribe("NameOwnerChanged");
            peer.badge(9);
            peer.list(&[":1.5"]);
            peer.badge(0);
            peer.owner(":1.6", ":1.6", "");
            peer.forward_through_exit(":1.6");
            peer.subscribe("Update");
            let trays = peer.finish();
            let counts: Vec<_> = trays.iter().map(|t| t.badges.first().and_then(|b| b.count)).collect();
            assert_eq!(counts, [Some(7), None]);
        });
    }

    #[test]
    fn a_late_property_reply_cannot_bring_back_an_icon_after_exit() {
        private_tray(|| {
            let peer = Peer::start();
            peer.ready();
            let late = peer.read(":1.5");
            peer.owner(":1.5", ":1.5", "");
            peer.forward_through_exit(":1.5");
            peer.worker.send(late).unwrap();
            assert!(peer.finish().iter().all(|t| t.items.is_empty()));
        });
    }

    #[test]
    fn browser_and_chrome_downloads_never_count_as_waiting_messages() {
        use olo_protocol::notifications::Attention;
        private_tray(|| {
            let peer = Peer::start();
            peer.ready();
            let update = |app: &str, path: &str, progress: bool, urgent: bool, waits: &'static str| {
                let props = HashMap::from([
                    ("count", Value::from(3i64)),
                    ("count-visible", Value::from(true)),
                    ("progress", Value::from(0.5f64)),
                    ("progress-visible", Value::from(progress)),
                    ("urgent", Value::from(urgent)),
                    ("olo-waits", Value::from(waits)),
                ]);
                let body = (format!("application://{app}.desktop"), props);
                let signal = zbus::Message::signal(path, LAUNCHER, "Update").unwrap().sender(":1.5").unwrap().destination(":1.1").unwrap().build(&body).unwrap();
                peer.conn.send(&signal).unwrap();
                peer.worker.send(peer.events.recv_timeout(GUARD).unwrap()).unwrap();
                let tray = peer.trays.recv_timeout(GUARD).unwrap();
                let badge = tray.badges.iter().find(|b| b.app == app).unwrap();
                assert_eq!((badge.count, badge.progress), (Some(3), progress.then_some(0.5)));
                olo_kit::store::flush();
                let rows: Vec<Attention> = olo_kit::store::load(&Attention::path()).unwrap_or_default();
                (badge.unread_count(), rows.into_iter().find(|r| r.app == app).map(|r| (r.count, r.urgent)))
            };
            for (app, path) in [("google-chrome", "/com/olodesktop/chrome/downloads"), ("olo-browser", "/com/olodesktop/browser/downloads")] {
                assert_eq!(update(app, path, true, false, "[]"), (None, None));
                assert_eq!(update(app, path, false, false, "[]"), (None, None));
                assert_eq!(update(app, path, true, true, "[]"), (None, Some((0, true))));
                let waiting = r#"[{"what":"Unread","place":"Inbox","shows":[]}]"#;
                assert_eq!(update(app, path, true, false, waiting), (Some(3), Some((3, false))));
                assert_eq!(update(app, "/inbox", true, false, "[]"), (Some(3), Some((3, false))));
            }
            assert_eq!(update("olo-slack", "/com/olodesktop/chrome/downloads", true, false, "[]"), (Some(3), Some((3, false))));
            peer.finish();
        });
    }

    #[test]
    fn a_name_handoff_removes_the_previous_icon_while_its_owner_is_still_running() {
        use olo_protocol::notifications::{Attention, WaitingTray};
        private_tray(|| {
            let peer = Peer::start();
            peer.ready();
            let name = "org.example.Notes";
            peer.badge(3);
            peer.worker.send(peer.events.recv_timeout(GUARD).unwrap()).unwrap();
            assert_eq!(peer.trays.recv_timeout(GUARD).unwrap().badges.len(), 1);
            peer.worker.send(Event::Positions(vec![(format!("{name}{ITEM_PATH}"), (415, 72))])).unwrap();
            peer.worker.send(peer.read(name)).unwrap();
            assert_eq!(peer.trays.recv_timeout(GUARD).unwrap().items[0].title, "Notes");
            olo_kit::store::flush();
            let rows: Vec<Attention> = olo_kit::store::load(&Attention::path()).unwrap();
            assert_eq!(rows[0].owner.as_ref().unwrap().sender, ":1.5");
            assert_eq!(rows[0].tray, Some(WaitingTray { path: ITEM_PATH.into(), at: (415, 72) }));
            peer.owner(name, ":1.5", ":1.6");
            peer.owner(":1.7", ":1.7", "");
            peer.forward_through_exit(":1.7");
            assert!(peer.trays.recv_timeout(GUARD).unwrap().items.is_empty());
            peer.worker.send(peer.read_as(name, ":1.6", "Notes")).unwrap();
            assert_eq!(peer.finish().last().unwrap().items.len(), 1);
            let rows: Vec<Attention> = olo_kit::store::load(&Attention::path()).unwrap();
            assert_eq!(rows[0].owner.as_ref().unwrap().sender, ":1.5");
            assert!(rows[0].tray.is_none(), "the replacement icon took another connection's waiting row");
        });
    }

    #[test]
    fn transient_badge_setup_failures_retry_with_fresh_owners_and_one_reader() {
        private_tray(|| {
            let peer = Peer::start();
            let old = Badge { app: "notes".into(), count: Some(7), sender: ":1.6".into(), ..Default::default() };
            save_badges(peer.conn.server_guid(), &[old]);
            olo_kit::store::flush();
            peer.subscribe("NameOwnerChanged");
            peer.refuse(peer.call("ListNames"));
            peer.list(&[":1.6"]);
            peer.refuse(peer.call("AddMatch"));
            peer.list(&[":1.5"]);
            peer.subscribe("Update");
            peer.badge(4);
            peer.owner(":1.5", ":1.5", "");
            peer.forward_through_exit(":1.5");
            let trays = peer.finish();
            let counts: Vec<_> = trays.iter().map(|t| t.badges.first().and_then(|b| b.count)).collect();
            assert_eq!(counts, [Some(7), None, Some(4), None]);
        });
    }

    #[test]
    fn a_delayed_handoff_leaves_the_next_owners_registration_and_icon() {
        private_tray(|| {
            let name = "org.example.Notes";
            let results = [false, true].map(|reply_first| {
                let peer = Peer::start();
                peer.ready();
                let public = Watcher::new(mpsc::channel().0, peer.items.clone());
                peer.worker.send(peer.read(name)).unwrap();
                assert_eq!(peer.trays.recv_timeout(GUARD).unwrap().items[0].title, "Notes");
                peer.owner(name, ":1.5", ":1.6");
                let gone = peer.events.recv_timeout(GUARD).unwrap();
                let reply = peer.read_as(name, ":1.6", "Calendar");
                for event in if reply_first { [reply, gone] } else { [gone, reply] } {
                    peer.worker.send(event).unwrap();
                }
                let trays = peer.finish();
                let titles: Vec<_> = trays.last().unwrap().items.iter().map(|i| i.title.clone()).collect();
                (public.registered_status_notifier_items(), titles)
            });
            let expected = (vec![format!("{name}{ITEM_PATH}")], vec![String::from("Calendar")]);
            assert_eq!(results, [expected.clone(), expected]);
        });
    }

    #[test]
    fn a_second_connection_can_register_the_service_exporting_the_icon() {
        private_tray(|| {
            let name = "org.example.Notes";
            for gone in [":1.6", ":1.5", name] {
                let peer = Peer::start();
                peer.ready();
                let public = Watcher::new(mpsc::channel().0, peer.items.clone());
                peer.register(name, ":1.6");
                peer.worker.send(peer.answer_read(":1.5", "Notes")).unwrap();
                peer.owner(gone, if gone == name { ":1.5" } else { gone }, "");
                peer.forward_through_exit(gone);
                let trays = peer.finish();
                let titles: Vec<_> = trays.iter().map(|t| t.items.first().map(|i| i.title.as_str())).collect();
                if gone == ":1.6" {
                    assert_eq!(titles, [Some("Notes")]);
                    assert_eq!(public.registered_status_notifier_items(), [format!("{name}{ITEM_PATH}")]);
                } else {
                    assert_eq!(titles, [Some("Notes"), None]);
                    assert!(public.registered_status_notifier_items().is_empty());
                }
            }
        });
    }

    #[test]
    fn reclaiming_a_name_before_an_earlier_exit_is_processed_keeps_the_new_icon() {
        private_tray(|| {
            let peer = Peer::start();
            peer.ready();
            let name = "org.example.Notes";
            let public = Watcher::new(mpsc::channel().0, peer.items.clone());
            peer.worker.send(peer.read(name)).unwrap();
            assert_eq!(peer.trays.recv_timeout(GUARD).unwrap().items[0].title, "Notes");
            peer.owner(name, ":1.5", "");
            let gone = peer.events.recv_timeout(GUARD).unwrap();
            peer.owner(name, "", ":1.5");
            let fresh = peer.read_as(name, ":1.5", "New notes");
            peer.worker.send(gone).unwrap();
            peer.worker.send(fresh).unwrap();
            let trays = peer.finish();
            assert_eq!(public.registered_status_notifier_items(), [format!("{name}{ITEM_PATH}")]);
            assert_eq!(trays.last().unwrap().items[0].title, "New notes");
        });
    }

    #[test]
    fn a_tray_item_announced_while_another_watcher_lists_its_icons_is_not_lost() {
        private_tray(|| {
            let (started, desk) = mpsc::channel();
            let peer = Peer::start_with(move |conn, tx| {
                started.send(conn.clone()).unwrap();
                listen_badges(conn, tx)
            });
            peer.ready();
            let desk = desk.recv_timeout(GUARD).unwrap();
            let (send, events) = mpsc::channel();
            let watcher = Watcher::new(send, peer.items.clone());
            let (done, ready) = mpsc::channel();
            std::thread::spawn(move || {
                follow_other_watcher(&desk, watcher);
                done.send(()).unwrap();
            });
            let announce = |key: &str| {
                let signal = zbus::Message::signal(WATCHER_PATH, WATCHER, "StatusNotifierItemRegistered").unwrap().sender(":1.8").unwrap().build(&key).unwrap();
                peer.conn.send(&signal).unwrap();
            };
            peer.conn.reply(&peer.call("RegisterStatusNotifierHost").header(), &()).unwrap();
            let get = peer.call("Get");
            announce(":1.5");
            peer.conn.reply(&get.header(), &Value::from(vec![":1.4"])).unwrap();
            ready.recv_timeout(GUARD).unwrap();
            announce(":1.6");
            let mut names = Vec::new();
            for _ in 0..3 {
                let Event::Registered(r) = events.recv_timeout(GUARD).unwrap() else { panic!("expected tray registration") };
                names.push(r.bus.clone());
                if r.bus == ":1.6" {
                    break;
                }
            }
            peer.finish();
            names.sort_unstable();
            assert_eq!(names, [":1.4", ":1.5", ":1.6"]);
        });
    }

    #[test]
    fn tray_order_a_change_can_overtake_the_first_icon() {
        private_tray(|| {
            let peer = Peer::start();
            peer.ready();
            // The registering connection need not own the service.
            peer.register("org.example.Notes", ":1.6");
            let first = peer.answer_read(":1.5", "Before");
            let change = || Event::Changed { sender: ":1.5".into(), path: ITEM_PATH.into(), menu: false };
            peer.worker.send(change()).unwrap();
            peer.worker.send(first).unwrap();
            // The badge lets us see the tray after both events without
            // waiting for an icon that should never appear.
            peer.badge(2);
            peer.worker.send(peer.events.recv_timeout(GUARD).unwrap()).unwrap();
            let waiting = peer.trays.recv_timeout(GUARD).unwrap();
            assert!(waiting.items.is_empty(), "stale icon: {:?}", waiting.items);
            let earlier = peer.call("GetAll");
            peer.worker.send(change()).unwrap();
            let latest = peer.call("GetAll");
            peer.worker.send(peer.answer_get(latest, ":1.5", "Latest", None)).unwrap();
            peer.worker.send(peer.answer_get(earlier, ":1.5", "Earlier", None)).unwrap();
            let trays = peer.finish();
            assert_eq!(trays.iter().map(|t| t.items[0].title.as_str()).collect::<Vec<_>>(), ["Latest"]);
        });
    }

    #[test]
    fn tray_order_a_sender_lost_before_the_exit_match_leaves_no_icon() {
        private_tray(|| {
            let peer = Peer::start();
            let add = peer.call("AddMatch");
            peer.register("org.example.Notes", ":1.6");
            peer.refuse(add);
            peer.worker.send(peer.answer_read(":1.5", "Notes")).unwrap();
            // The actual exporter went away before exits were delivered.
            peer.subscribe("NameOwnerChanged");
            peer.list(&[":1.6"]);
            peer.subscribe("Update");
            let public = Watcher::new(mpsc::channel().0, peer.items.clone());
            let trays = peer.finish();
            assert!(trays.last().is_none_or(|t| t.items.is_empty()), "a departed sender left its icon: {trays:?}");
            assert!(public.registered_status_notifier_items().is_empty());
        });
    }

    #[test]
    fn tray_order_a_retry_keeps_only_queued_counts_from_live_senders() {
        private_tray(|| {
            for alive in [true, false] {
                let peer = Peer::start();
                peer.subscribe("NameOwnerChanged");
                peer.list(&[":1.5", ":1.6"]);
                peer.refuse(peer.call("AddMatch"));
                let retry = peer.call("ListNames");
                // The bus can still address an update directly to Deskbar
                // while it waits for this retry's list of connections.
                peer.badge(4);
                let gone = if alive { ":1.6" } else { ":1.5" };
                peer.owner(gone, gone, "");
                peer.forward_through_exit(gone);
                let live = if alive { ":1.5" } else { ":1.6" };
                peer.conn.reply(&retry.header(), &[live].as_slice()).unwrap();
                peer.subscribe("Update");
                let trays = peer.finish();
                let shown = trays.iter().flat_map(|tray| tray.badges.iter().filter_map(|b| b.count)).collect::<Vec<_>>();
                assert_eq!(shown, if alive { vec![4] } else { vec![] }, "a retry replayed a departed sender's count");
            }
        });
    }

    #[test]
    fn a_late_tray_menu_cannot_replace_a_newer_menu_or_restore_a_removed_one() {
        private_tray(|| {
            let peer = Peer::start();
            peer.ready();
            peer.register(":1.5", ":1.5");
            let get = |menu| peer.answer_get(peer.call("GetAll"), ":1.5", "Notes", menu);
            let change = |menu| Event::Changed { sender: ":1.5".into(), path: if menu { "/Menu" } else { ITEM_PATH }.into(), menu };
            peer.worker.send(get(Some("/Menu"))).unwrap();
            let early = peer.answer_layout("/Menu", "Old");
            peer.worker.send(change(true)).unwrap();
            peer.worker.send(peer.answer_layout("/Menu", "New")).unwrap();
            peer.worker.send(early).unwrap();
            peer.worker.send(change(true)).unwrap();
            let late = peer.answer_layout("/Menu", "Stale");
            peer.worker.send(change(false)).unwrap();
            peer.worker.send(get(None)).unwrap();
            peer.worker.send(late).unwrap();
            let trays = peer.finish();
            let labels: Vec<_> = trays.iter().map(|t| t.items[0].menu.as_ref().map(|menu| menu[0].label.as_str())).collect();
            assert_eq!(labels, [None, Some("New"), None]);
        });
    }

    #[test]
    fn an_icon_can_change_after_a_repeat_registration_fails_to_read_it() {
        private_tray(|| {
            for (name, menu) in [("org.example.Notes", None), (":1.5", None), (ITEM_PATH, None), ("org.example.Notes", Some("/Menu"))] {
                let peer = Peer::start();
                peer.ready();
                let change = || Event::Changed { sender: ":1.5".into(), path: menu.unwrap_or(ITEM_PATH).into(), menu: menu.is_some() };
                let get = |title: &str| peer.answer_get(peer.call("GetAll"), ":1.5", title, menu);
                peer.register(name, ":1.5");
                peer.worker.send(get("Notes")).unwrap();
                assert_eq!(peer.trays.recv_timeout(GUARD).unwrap().items[0].title, "Notes");
                if let Some(path) = menu {
                    peer.worker.send(peer.answer_layout(path, "Open")).unwrap();
                    assert_eq!(peer.trays.recv_timeout(GUARD).unwrap().items[0].menu.as_ref().unwrap()[0].label, "Open");
                }
                peer.worker.send(change()).unwrap();
                let late = menu.map_or_else(|| get("Old notes"), |path| peer.answer_layout(path, "Old action"));
                peer.register(name, ":1.5");
                peer.refuse(peer.call("GetAll"));
                peer.worker.send(late).unwrap();
                peer.worker.send(change()).unwrap();
                peer.worker.send(get("Two notes")).unwrap();
                if let Some(path) = menu {
                    peer.worker.send(peer.answer_layout(path, "Open latest")).unwrap();
                }
                let trays = peer.finish();
                assert_eq!(trays.len(), if menu.is_some() { 2 } else { 1 }, "a stale reply repainted the icon");
                assert_eq!(trays[0].items[0].title, "Two notes");
                if menu.is_some() {
                    assert_eq!(trays[1].items[0].menu.as_ref().unwrap()[0].label, "Open latest");
                }
            }
        });
    }

    #[test]
    fn a_live_badge_appears_while_the_update_match_is_refused() {
        private_tray(|| {
            let peer = Peer::start();
            let badge = Badge { app: "notes".into(), count: Some(7), sender: ":1.5".into(), ..Default::default() };
            save_badges(peer.conn.server_guid(), std::slice::from_ref(&badge));
            olo_kit::store::flush();
            peer.subscribe("NameOwnerChanged");
            peer.list(&[":1.5"]);
            peer.refuse(peer.call("AddMatch"));
            let retry = peer.call("ListNames");
            let shown = peer.trays.try_recv().ok().map(|t| t.badges);
            peer.conn.reply(&retry.header(), &[":1.5"].as_slice()).unwrap();
            peer.refuse(peer.call("AddMatch"));
            let later = peer.finish();
            assert_eq!(shown, Some(vec![badge]));
            assert!(later.is_empty(), "the retry drew the same count twice");
        });
    }

    #[test]
    fn a_failed_first_list_clears_attention_but_keeps_the_cache_for_recovery() {
        use olo_protocol::notifications::Attention;
        private_tray(|| {
            let peer = Peer::start();
            let old = Badge { app: "notes".into(), count: Some(7), sender: ":1.6".into(), ..Default::default() };
            let live = Badge { app: "mail".into(), count: Some(4), sender: ":1.5".into(), ..Default::default() };
            let saved = vec![old, live.clone()];
            save_badges(peer.conn.server_guid(), &saved);
            let stale = Attention { app: "notes".into(), count: 7, ..Default::default() };
            olo_kit::store::save_bytes(Attention::path(), serde_json::to_vec(&[stale]).unwrap());
            olo_kit::store::flush();
            peer.subscribe("NameOwnerChanged");
            peer.refuse(peer.call("ListNames"));
            let retry = peer.call("ListNames");
            olo_kit::store::flush();
            let waiting: Vec<Attention> = olo_kit::store::load(&Attention::path()).unwrap();
            let (bus, cached): (String, Vec<Badge>) = olo_kit::store::load(&badges_path()).unwrap();
            assert_eq!(bus, peer.conn.server_guid());
            peer.refuse(retry);
            peer.list(&[":1.5"]);
            peer.subscribe("Update");
            let trays = peer.finish();
            let restored: Vec<Attention> = olo_kit::store::load(&Attention::path()).unwrap();
            assert_eq!(waiting, []);
            assert_eq!(cached, saved);
            let owner = olo_protocol::notifications::BadgeOwner { bus, sender: live.sender.clone() };
            assert_eq!(restored, [Attention { app: "mail".into(), count: 4, owner: Some(owner), ..Default::default() }]);
            assert_eq!(trays.len(), 1);
            assert_eq!(trays[0].badges, [live]);
        });
    }

    #[test]
    fn a_refused_update_match_does_not_leave_a_dead_sender_in_attention() {
        use olo_protocol::notifications::Attention;
        private_tray(|| {
            let peer = Peer::start();
            let badge = Badge { app: "notes".into(), count: Some(7), sender: ":1.5".into(), ..Default::default() };
            save_badges(peer.conn.server_guid(), &[badge]);
            let old = Attention { app: "notes".into(), count: 7, ..Default::default() };
            olo_kit::store::save_bytes(Attention::path(), serde_json::to_vec(&[old]).unwrap());
            olo_kit::store::flush();
            peer.subscribe("NameOwnerChanged");
            peer.list(&[]);
            peer.refuse(peer.call("AddMatch"));
            // Until this reply, the only snapshot is the first one.
            let retry = peer.call("ListNames");
            olo_kit::store::flush();
            let waiting: Vec<Attention> = olo_kit::store::load(&Attention::path()).unwrap();
            peer.refuse(retry);
            peer.finish();
            assert_eq!(waiting, []);
        });
    }

    #[test]
    fn a_direct_clear_survives_a_failed_update_match_and_a_fresh_list() {
        private_tray(|| {
            let peer = Peer::start();
            let badge = Badge { app: "notes".into(), count: Some(7), sender: ":1.5".into(), ..Default::default() };
            save_badges(peer.conn.server_guid(), &[badge]);
            olo_kit::store::flush();
            peer.subscribe("NameOwnerChanged");
            peer.list(&[":1.5"]);
            peer.refuse(peer.call("AddMatch"));
            peer.badge(0);
            peer.owner(":1.6", ":1.6", "");
            peer.forward_through_exit(":1.6");
            peer.list(&[":1.5"]);
            peer.subscribe("Update");
            let bus = peer.conn.server_guid().to_owned();
            let trays = peer.finish();
            assert!(trays.last().is_none_or(|t| t.badges.is_empty()), "the retry restored the cleared count");
            assert!(kept_badges(&bus, &HashSet::from([":1.5".into()])).is_empty(), "the next Deskbar would restore it");
        });
    }

    #[test]
    fn a_failed_reader_spawn_leaves_the_tray_serving_icons_until_retry() {
        private_tray(|| {
            let (registered, wait) = mpsc::channel();
            let mut first = true;
            let peer = Peer::start_with(move |conn, tx| {
                if std::mem::take(&mut first) {
                    wait.recv_timeout(GUARD).unwrap();
                    return Err(std::io::Error::other("no thread available").into());
                }
                listen_badges(conn, tx)
            });
            peer.register(":1.5", ":1.5");
            registered.send(()).unwrap();
            // The worker starts reading the icon during backoff.
            let get = peer.call("GetAll");
            peer.ready();
            peer.worker.send(peer.answer_get(get, ":1.5", "Notes", None)).unwrap();
            peer.owner(":1.5", ":1.5", "");
            peer.forward_through_exit(":1.5");
            let trays = peer.finish();
            assert_eq!(trays[0].items[0].title, "Notes");
            assert!(trays.last().unwrap().items.is_empty());
        });
    }

    fn saved_badge(conn: &Connection, app: &str, count: i64) -> Badge {
        let wait = olo_protocol::notifications::Waits { what: format!("Note {count}"), ..Default::default() };
        Badge { app: app.into(), count: Some(count), sender: conn.unique_name().unwrap().to_string(), waits: vec![wait], ..Default::default() }
    }

    fn with_badge_senders(test: impl FnOnce(Connection, Connection, Connection, Connection)) {
        use crate::power_test::{Broker, in_sandbox};
        if in_sandbox("badges", &[]) {
            let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
            let _bus = Broker::start(&address);
            let connect = || zbus::blocking::connection::Builder::address(address.as_str()).unwrap().build().unwrap();
            test(connect(), connect(), connect(), connect());
        }
    }

    #[test]
    #[ignore = "live: private launcher senders with olo-bus and bubblewrap"]
    fn restored_badges_keep_the_first_live_owner_across_spellings() {
        with_badge_senders(|desk, a, b, c| {
            let first = saved_badge(&a, "notes", 1);
            let second = saved_badge(&b, "Notes", 2);
            let old = [first.clone(), second.clone()];
            save_badges(desk.server_guid(), &old);
            olo_kit::store::flush();
            let (tx, _rx) = mpsc::channel();
            let mut feed = listen_badges(&desk, tx).unwrap();
            let (_, owners) = feed.snapshot(&desk).unwrap();
            feed.subscribe(&desk).unwrap();
            let mut badges = kept_badges(desk.server_guid(), &owners);
            let restored = badges.clone();

            let count = |n: i64| HashMap::from([("count".into(), OwnedValue::from(n))]);
            receive_badge(&mut badges, second.sender, "application://Notes.desktop", false, &count(0));
            remove_badges(&mut badges, &first.sender);
            let next = saved_badge(&c, "notes", 3);
            assert!(receive_badge(&mut badges, next.sender.clone(), "application://notes.desktop", false, &count(3)), "a cleared duplicate blocked the next owner");
            assert_eq!(badges[0].sender, next.sender);
            assert!(badges[0].waits.is_empty());
            assert_eq!(restored, [first]);
            olo_kit::store::flush();
            let (_, saved): (String, Vec<Badge>) = olo_kit::store::load(&badges_path()).unwrap();
            assert_eq!(saved, restored);
            assert!(kept_badges(desk.server_guid(), &HashSet::new()).is_empty());
            olo_kit::store::flush();
            assert!(kept_badges(desk.server_guid(), &owners).is_empty());
        });
    }

    #[test]
    #[ignore = "live: private launcher senders with olo-bus and bubblewrap"]
    fn restored_owner_precedes_updates_queued_during_startup() {
        with_badge_senders(|desk, a, b, c| {
            let first = saved_badge(&a, "notes", 1);
            save_badges(desk.server_guid(), &[first]);
            olo_kit::store::flush();
            let (tx, rx) = mpsc::channel();
            let mut feed = listen_badges(&desk, tx).unwrap();
            let (_, owners) = feed.snapshot(&desk).unwrap();
            feed.subscribe(&desk).unwrap();
            // Hold the saved file read until the competing update, exit and handoff are queued.
            let next = || rx.recv_timeout(crate::power_test::HANG_GUARD).unwrap();
            let post = |conn: &Connection, n: i64| {
                let props = HashMap::from([("count", Value::from(n))]);
                conn.emit_signal(None::<&str>, "/notes", LAUNCHER, "Update", &("application://notes.desktop", props)).unwrap();
                next()
            };
            let competing = post(&b, 2);
            a.close().unwrap();
            let exit = next();
            let handoff = post(&c, 3);

            let mut badges = kept_badges(desk.server_guid(), &owners);
            for event in [competing, exit, handoff] {
                match event {
                    Event::Badge { sender, app, downloads, props, .. } => {
                        receive_badge(&mut badges, sender, &app, downloads, &props);
                    }
                    Event::Gone { name: sender, .. } => {
                        remove_badges(&mut badges, &sender);
                    }
                    _ => panic!("unexpected tray event"),
                }
            }
            assert_eq!(badges.len(), 1);
            assert_eq!(badges[0].count, Some(3), "the competing update took the saved owner's badge before its exit");
            assert_eq!(badges[0].sender, c.unique_name().unwrap().as_str());
        });
    }

    #[test]
    fn badges_follow_updates() {
        let props = |pairs: &[(&str, Value<'static>)]| pairs.iter().map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap())).collect::<HashMap<_, _>>();
        let mut b = Badge { app: "slack".into(), ..Default::default() };
        update_badge(&mut b, false, &props(&[("count", Value::from(3i64)), ("count-visible", Value::from(true))]));
        assert_eq!(b.count, Some(3));
        // A progress alone keeps the count.
        update_badge(&mut b, false, &props(&[("progress", Value::from(0.4f64)), ("progress-visible", Value::from(true))]));
        assert_eq!((b.count, b.progress), (Some(3), Some(0.4)));
        update_badge(&mut b, false, &props(&[("count-visible", Value::from(false)), ("urgent", Value::from(true))]));
        assert_eq!((b.count, b.urgent), (None, true));
        // Zero unread is no count.
        update_badge(&mut b, false, &props(&[("count", Value::from(0i64)), ("count-visible", Value::from(true))]));
        assert_eq!(b.count, None);
        // An Olo app's what-waits-where, kept until it says again.
        let w = r#"[{"what":"Claude Code needs your answer","place":"Fix login","shows":["--show-shell","9"]}]"#;
        update_badge(&mut b, false, &props(&[("count", Value::from(1i64)), ("olo-waits", Value::from(w))]));
        assert_eq!(b.waits.iter().map(|w| (w.place.as_str(), w.shows.clone())).collect::<Vec<_>>(), [("Fix login", vec!["--show-shell".to_owned(), "9".to_owned()])]);
        update_badge(&mut b, false, &props(&[("urgent", Value::from(false))]));
        assert_eq!(b.waits.len(), 1);
        update_badge(&mut b, false, &props(&[("count", Value::from(0i64)), ("olo-waits", Value::from("[]"))]));
        assert!(b.waits.is_empty());
    }

    #[test]
    fn layout_nodes() {
        // As GetLayout sends a child: (ia{sv}av) in a variant, each
        // property in its own.
        let props: HashMap<String, Value> = HashMap::from([
            ("label".to_owned(), Value::from("_Quit")),
            ("toggle-type".to_owned(), Value::from("checkmark")),
            ("toggle-state".to_owned(), Value::from(1i32)),
            ("enabled".to_owned(), Value::from(false)),
        ]);
        let node = Value::Value(Box::new(Value::from((7i32, props, Vec::<Value>::new()))));
        let e = entry(&node).unwrap();
        assert_eq!((e.id, e.label.as_str(), e.enabled, e.check), (7, "Quit", false, Some(true)));
        let hidden: HashMap<String, Value> = HashMap::from([("visible".to_owned(), Value::from(false))]);
        assert!(entry(&Value::from((8i32, hidden, Vec::<Value>::new()))).is_none());
    }

    #[test]
    fn menus_become_olo_menus() {
        let e = |id, label: &str| Entry { id, label: label.into(), enabled: true, ..Default::default() };
        let sep = Entry { separator: true, ..Default::default() };
        let entries = vec![
            sep.clone(),
            e(1, "Show Slack"),
            sep.clone(),
            sep.clone(),
            Entry { check: Some(true), ..e(2, "Launch at login") },
            Entry { children: vec![e(4, "Away")], ..e(3, "Status") },
            sep.clone(),
        ];
        let m = menu("Slack", &entries);
        assert_eq!(m.items.len(), 4);
        assert!(matches!(&m.items[0], olo_kit::MenuItem::Action(a) if a.command == "sni:1"));
        assert!(matches!(&m.items[1], olo_kit::MenuItem::Separator));
        assert!(matches!(&m.items[2], olo_kit::MenuItem::Action(a) if a.checked));
        assert!(matches!(&m.items[3], olo_kit::MenuItem::Submenu(s) if s.title == "Status"));
    }
}
