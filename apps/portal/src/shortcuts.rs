//! The GlobalShortcuts portal (`org.freedesktop.impl.portal.GlobalShortcuts`):
//! an app's keys that work whatever has the keyboard (Discord's
//! push-to-talk, a browser extension's command, a recorder's start/stop).
//! The first time an app binds them, Olo asks (a BAlert listing each
//! shortcut and its keys; ones Olo or another app already has are shown
//! as unavailable); what was allowed is remembered per app
//! (`$XDG_CONFIG_HOME/olo/global-shortcuts.json`) so the same keys don't
//! ask again. A session holds a connection to app_server that took the
//! keys (`GrabKeys`); their presses and releases come back on it and go
//! to the app as Activated and Deactivated; closing the session lets them
//! go.

use olo_sync::Mutex;
use std::{
    collections::{HashMap, HashSet},
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

use olo_kit::{
    Bounds, ClickEvent, Cx, Element, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, canvas, div, metrics as m, point, px, size,
    style::{self, Align},
    theme,
    widgets::{
        AlertFrame, Button,
        alert::{ALERT_TEXT_X, alert_title, button_row, paragraph, paragraph_height},
    },
};
use olo_protocol::{Client, ClientError, Event, Reply, Request, shortcuts::Chord};
use serde::{Deserialize, Serialize};
use zbus::{
    names::OwnedUniqueName,
    object_server::SignalEmitter,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

use crate::{
    portal::ToUi,
    session::{Lifetime, Registry},
    ui::{self, Answer},
};

const PATH: &str = "/org/freedesktop/portal/desktop";
const WIDTH: f32 = 440.0;
const ICON: &str = "keyboard";
const COLUMN: f32 = WIDTH - ALERT_TEXT_X - m::WINDOW_INSET;

/// One of an app's shortcuts: its id, what it does, the keys it wants
/// (as a [`Chord`] is written; None: none suggested or not readable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wanted {
    pub id: String,
    pub description: String,
    pub keys: Option<String>,
}

/// An XDG shortcut trigger ("CTRL+SHIFT+a", "LOGO+F12": xkb's modifier
/// and keysym names) as a [`Chord`] is written ("Ctrl+Shift+A").
pub fn trigger(s: &str) -> Option<String> {
    let mut parts: Vec<&str> = s.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
    let key = parts.pop()?;
    let mut mods = String::new();
    for p in parts {
        mods.push_str(match p.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" | "PRIMARY" => "Ctrl+",
            "ALT" => "Alt+",
            "SHIFT" => "Shift+",
            "LOGO" | "SUPER" | "META" => "Cmd+",
            // Num Lock isn't a modifier here.
            "NUM" => "",
            _ => return None,
        });
    }
    let named = match key {
        "BackSpace" => "Backspace".to_owned(),
        "Prior" | "Page_Up" => "PageUp".into(),
        "Next" | "Page_Down" => "PageDown".into(),
        "KP_Enter" => "KeypadEnter".into(),
        "bracketleft" => "BracketLeft".into(),
        "bracketright" => "BracketRight".into(),
        k => {
            let mut c = k.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        }
    };
    let written = format!("{mods}{named}");
    written.parse::<Chord>().ok().map(|c| c.to_string())
}

/// What each app was allowed, by app id: its shortcuts with their keys.
type Allowed = HashMap<String, Vec<Wanted>>;

fn allowed_path() -> Option<std::path::PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or_else(|| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(config.join("olo").join("global-shortcuts.json"))
}

// Keep each read and update of the shared file together on a worker.
// A different question can finish while the person decides.
static PERMISSIONS: Mutex<()> = Mutex::new(());

fn load_allowed() -> Allowed {
    let _reading = PERMISSIONS.lock().unwrap();
    allowed_path().and_then(|p| olo_kit::store::load(&p)).unwrap_or_default()
}

/// The app_server connection holding a session's keys: made again when
/// app_server restarts (an upgrade), until the session closes.
#[derive(Default)]
struct Grab {
    // A new bind cancels this bind's question without ending the session.
    question: Lifetime,
    stream: Mutex<Option<UnixStream>>,
}

impl Grab {
    /// Let Close or a new binding interrupt even a pending GrabKeys.
    fn take(&self, sessions: &Mutex<Table>, bound: &mut [Wanted]) -> Result<Client, ClientError> {
        if self.closed() {
            return Err(ClientError::Closed);
        }
        let keys = bound.iter().filter_map(|w| Some((w.id.clone(), w.keys.clone()?))).collect();
        let mut client = Client::connect_until(Instant::now() + Duration::from_secs(10))?;
        {
            // A reconnect may have started before handover. Install
            // the socket while the handover can still interrupt it.
            let table = sessions.lock().unwrap();
            if table.handed_over.is_some() || self.closed() {
                return Err(ClientError::Closed);
            }
            *self.stream.lock().unwrap() = Some(client.closer()?);
        }
        let Reply::KeysGrabbed { refused } = client.request(&Request::GrabKeys { keys })? else { return Err(ClientError::Closed) };
        client.clear_deadline()?;
        for w in bound.iter_mut().filter(|w| refused.contains(&w.id)) {
            w.keys = None;
        }
        Ok(client)
    }

    /// Send the releases for any keys still down when the connection
    /// ends. The next app_server may refuse those keys.
    fn forward(&self, conn: &zbus::Connection, path: &OwnedObjectPath, mut client: Client) {
        let Ok(emitter) = SignalEmitter::new(conn, PATH) else { return };
        let signal = |id: &str, pressed| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            let options = HashMap::new();
            let r = if pressed {
                zbus::block_on(GlobalShortcuts::activated(&emitter, path.clone(), id, now, options))
            } else {
                zbus::block_on(GlobalShortcuts::deactivated(&emitter, path.clone(), id, now, options))
            };
            if let Err(e) = r {
                tracing::debug!("portal: shortcut {id}: {e}");
            }
        };
        let mut down = HashSet::new();
        while let Ok(reply) = client.read() {
            if self.closed() {
                break;
            }
            let Reply::Event { event: Event::KeyGrab { id, pressed } } = reply else { continue };
            let changed = if pressed { down.insert(id.clone()) } else { down.remove(&id) };
            if changed {
                signal(&id, pressed);
            }
        }
        for id in down {
            signal(&id, false);
        }
    }

    fn interrupt(&self) {
        if let Some(s) = self.stream.lock().unwrap().take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn close(&self) {
        self.question.cancel();
        self.interrupt();
    }

    fn closed(&self) -> bool {
        self.question.closed()
    }
}

// Dropping the last sender wakes everyone waiting on the receiver.
type Wait = (async_channel::Sender<()>, async_channel::Receiver<()>);

/// A session: its app, its shortcuts as bound, and the keys it holds.
#[derive(Serialize, Deserialize)]
struct Session {
    owner: OwnedUniqueName,
    app: String,
    bound: Vec<Wanted>,
    #[serde(skip)]
    lifetime: Lifetime,
    /// The sender goes away on validation or removal. Waiters check the
    /// lifetime again, since the name may already have a new owner.
    #[serde(skip)]
    checking: Option<Wait>,
    #[serde(skip)]
    grab: Option<Arc<Grab>>,
}

impl Session {
    fn current(&self, grab: &Arc<Grab>) -> bool {
        self.grab.as_ref().is_some_and(|g| Arc::ptr_eq(g, grab)) && !self.lifetime.closed()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(g) = self.grab.take() {
            g.close();
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Table {
    bus: String,
    sessions: HashMap<OwnedObjectPath, Session>,
    #[serde(skip)]
    handed_over: Option<Wait>,
    // Only the listeners hold senders. A timed-out handover can stop
    // waiting without forgetting a listener that is still writing.
    #[serde(skip)]
    forwarding: Option<(async_channel::WeakSender<()>, async_channel::Receiver<()>)>,
}

impl Table {
    fn track_listener(&mut self) -> async_channel::Sender<()> {
        if let Some((listeners, _)) = &self.forwarding
            && let Some(listener) = listeners.upgrade()
        {
            return listener;
        }
        let (listener, done) = async_channel::bounded(1);
        self.forwarding = Some((listener.downgrade(), done));
        listener
    }
}

#[derive(Clone, Default)]
pub(crate) struct Sessions(Arc<Mutex<Table>>);

impl From<Table> for Sessions {
    fn from(table: Table) -> Self {
        Self(Arc::new(Mutex::new(table)))
    }
}

impl Sessions {
    pub fn hand_over(&self) -> (olo_sync::MutexGuard<'_, Table>, Option<async_channel::Receiver<()>>) {
        let mut table = self.0.lock().unwrap();
        let (stayed, wait) = async_channel::bounded(1);
        table.handed_over = Some((stayed, wait.clone()));
        for session in table.sessions.values() {
            session.lifetime.handed_over(wait.clone());
            if let Some(grab) = &session.grab {
                if session.bound.is_empty() {
                    // The next process won't know about an unfinished bind.
                    grab.close();
                } else {
                    grab.interrupt();
                }
            }
        }
        let done = table.forwarding.as_ref().map(|(_, done)| done.clone());
        (table, done)
    }

    pub fn carry_on(&self) {
        self.0.lock().unwrap().handed_over = None;
    }

    /// Only the original frontend can use the result. The registry
    /// handles Close separately, even while Introspect is outstanding.
    async fn verified(&self, path: &OwnedObjectPath, header: zbus::message::Header<'_>) -> Option<Lifetime> {
        let owner = header.sender()?;
        let (lifetime, checking) = {
            let table = self.0.lock().unwrap();
            let session = table.sessions.get(path).filter(|s| s.owner.as_str() == owner.as_str())?;
            (session.lifetime.clone(), session.checking.as_ref().map(|(_, wait)| wait.clone()))
        };
        if let Some(checking) = checking {
            _ = checking.recv().await;
        }
        Some(lifetime)
    }

    fn remember(&self, path: OwnedObjectPath, grab: Arc<Grab>, app: String, wanted: Vec<Wanted>) {
        let _writing = PERMISSIONS.lock().unwrap();
        let Some(file) = allowed_path() else { return };
        let mut allowed: Allowed = olo_kit::store::load(&file).unwrap_or_default();
        allowed.insert(app, wanted);
        let Ok(bytes) = serde_json::to_vec_pretty(&allowed) else { return };
        // Check and queue together. A rebind can cancel us even during
        // the read above. Keep disk I/O outside the table lock.
        let table = self.0.lock().unwrap();
        if table.handed_over.is_some() || grab.closed() || !table.sessions.get(&path).is_some_and(|s| s.current(&grab)) {
            return;
        }
        olo_kit::store::save_bytes(file, bytes);
        drop(table);
        olo_kit::store::flush();
    }

    fn release(&self, path: OwnedObjectPath) -> Box<dyn FnOnce() + Send + Sync> {
        let sessions = self.clone();
        Box::new(move || {
            sessions.0.lock().unwrap().sessions.remove(&path);
        })
    }

    /// After a bind we have a connection. After exec the listener must
    /// take the keys first, even if app_server isn't up yet.
    fn listen(&self, conn: zbus::Connection, path: OwnedObjectPath, grab: Arc<Grab>, first: Option<Client>) -> std::io::Result<()> {
        let sessions = Arc::downgrade(&self.0);
        let listen = move || {
            let mut client = first;
            let mut wait = false;
            loop {
                if let Some(c) = client.take() {
                    let sending = {
                        let Some(sessions) = sessions.upgrade() else { return };
                        let mut table = sessions.lock().unwrap();
                        let Some(s) = table.sessions.get(&path).filter(|s| s.current(&grab)) else { return };
                        if table.handed_over.is_some() {
                            None
                        } else {
                            let sending = s.lifetime.forwarding();
                            Some((sending, table.track_listener()))
                        }
                    };
                    if let Some(_sending) = sending {
                        grab.forward(&conn, &path, c);
                    }
                    wait = true;
                }
                grab.stream.lock().unwrap().take();
                if wait && !grab.closed() {
                    std::thread::sleep(Duration::from_secs(1));
                }
                if grab.closed() {
                    return;
                }
                wait = true;
                let Some(sessions) = sessions.upgrade() else { return };
                let mut bound = {
                    let table = sessions.lock().unwrap();
                    if let Some((_, wait)) = &table.handed_over {
                        let wait = wait.clone();
                        drop(table);
                        _ = wait.recv_blocking();
                        continue;
                    }
                    let Some(s) = table.sessions.get(&path).filter(|s| s.current(&grab)) else { return };
                    s.bound.clone()
                };
                match grab.take(&sessions, &mut bound) {
                    Ok(c) => client = Some(c),
                    Err(ClientError::Server(_)) => bound.iter_mut().for_each(|w| w.keys = None),
                    Err(_) => continue,
                }
                // Don't restore refused keys on a later restart. Close
                // or a new bind may have overtaken this reply.
                let mut table = sessions.lock().unwrap();
                if table.handed_over.is_some() {
                    client = None;
                    continue;
                }
                let Some(s) = table.sessions.get_mut(&path).filter(|s| s.current(&grab)) else { return };
                s.bound = bound;
                if !s.bound.iter().any(|w| w.keys.is_some()) {
                    grab.close();
                    return;
                }
            }
        };
        std::thread::Builder::new().name("portal-shortcuts".into()).spawn(listen)?;
        Ok(())
    }
}

/// What the dialog was asked.
pub struct Ask {
    pub request: String,
    pub parent: String,
    pub app: String,
    /// Each shortcut, and whether its keys are free to take.
    pub rows: Vec<(Wanted, bool)>,
    pub reply: async_channel::Sender<bool>,
}

#[derive(Clone)]
pub struct GlobalShortcuts {
    registry: Registry,
    pub to_ui: Arc<dyn Fn(ToUi) + Send + Sync>,
    sessions: Sessions,
}

impl GlobalShortcuts {
    pub fn new(to_ui: Arc<dyn Fn(ToUi) + Send + Sync>, registry: Registry, sessions: Sessions) -> Self {
        GlobalShortcuts { to_ui, registry, sessions }
    }

    /// Restore the backend objects before taking the bus name. Checking
    /// the frontend and taking keys can wait until callers can reach us.
    pub async fn restore(&self, conn: &zbus::Connection) -> Vec<(OwnedObjectPath, Lifetime)> {
        let saved: Vec<_> = {
            let mut table = self.sessions.0.lock().unwrap();
            // A unique name can belong to someone else on another bus.
            let bus = conn.server_guid().as_str();
            if table.bus != bus {
                table.sessions.clear();
                table.bus = bus.to_owned();
            }
            table
                .sessions
                .iter_mut()
                .map(|(path, s)| {
                    s.checking = Some(async_channel::bounded(1));
                    (path.clone(), s.owner.clone(), s.lifetime.clone())
                })
                .collect()
        };
        let mut restored = Vec::new();
        for (path, owner, lifetime) in saved {
            if self.registry.restore(conn, &owner, &path, lifetime.clone(), self.sessions.release(path.clone())).await {
                restored.push((path, lifetime));
            } else {
                self.sessions.0.lock().unwrap().sessions.remove(&path);
            }
        }
        restored
    }

    pub fn resume(&self, conn: &zbus::Connection, restored: Vec<(OwnedObjectPath, Lifetime)>) {
        for (path, lifetime) in restored {
            let (keys, bus) = (self.clone(), conn.clone());
            let resume = async move {
                if !keys.registry.still_open(&bus, &path, &lifetime).await {
                    return;
                }
                let grab = {
                    let mut table = keys.sessions.0.lock().unwrap();
                    let Some(s) = table.sessions.get_mut(&path) else { return };
                    if !s.lifetime.same(&lifetime) {
                        return;
                    }
                    s.checking = None;
                    if !s.bound.iter().any(|w| w.keys.is_some()) {
                        return;
                    }
                    s.grab.get_or_insert_default().clone()
                };
                if let Err(e) = keys.sessions.listen(bus.clone(), path.clone(), grab, None) {
                    tracing::warn!("portal: couldn't listen for shortcuts: {e}");
                    keys.registry.stop(&bus, &path, &lifetime).await;
                }
            };
            conn.executor().spawn(resume, "portal-restore-shortcuts").detach();
        }
    }
}

/// The shortcuts as the portal gives them back: each id with its
/// description and how its keys read ("⌃⌥K"; "" for none).
fn listed(bound: &[Wanted]) -> Vec<(String, HashMap<String, OwnedValue>)> {
    bound
        .iter()
        .map(|w| {
            let keys = w.keys.as_deref().and_then(|k| k.parse::<Chord>().ok()).map(|c| c.symbols()).unwrap_or_default();
            let props = HashMap::from([
                ("description".to_owned(), OwnedValue::try_from(Value::from(w.description.clone())).expect("a string")),
                ("trigger_description".to_owned(), OwnedValue::try_from(Value::from(keys)).expect("a string")),
            ]);
            (w.id.clone(), props)
        })
        .collect()
}

fn results(bound: &[Wanted]) -> HashMap<String, OwnedValue> {
    HashMap::from([("shortcuts".to_owned(), OwnedValue::try_from(Value::from(listed(bound))).expect("no file descriptors"))])
}

#[zbus::interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
impl GlobalShortcuts {
    async fn create_session(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        _options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let Some(owner) = header.sender().map(|owner| owner.to_owned().into()) else { return (2, HashMap::new()) };
        let created = self
            .registry
            .create(conn, header, &session_handle, |lifetime| {
                let mut table = self.sessions.0.lock().unwrap();
                if table.handed_over.is_some() {
                    return None;
                }
                table.sessions.insert(session_handle.clone(), Session { owner, lifetime, app: app_id, bound: Vec::new(), checking: None, grab: None });
                Some(self.sessions.release(session_handle.clone()))
            })
            .await;
        if !created {
            return (2, HashMap::new());
        }
        (0, HashMap::from([("session_handle".to_owned(), OwnedValue::try_from(Value::from(session_handle.to_string())).expect("a string"))]))
    }

    #[allow(clippy::too_many_arguments)]
    async fn bind_shortcuts(
        &self,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        shortcuts: Vec<(String, HashMap<String, OwnedValue>)>,
        parent_window: String,
        _options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let Some(lifetime) = self.sessions.verified(&session_handle, header).await else { return (2, HashMap::new()) };
        // A new binding releases the old one before probing the keys.
        // Nothing from an unfinished question belongs in a snapshot.
        let grab = Arc::new(Grab::default());
        let (app, sending) = {
            let mut table = self.sessions.0.lock().unwrap();
            if table.handed_over.is_some() {
                return (2, HashMap::new());
            }
            let Some(s) = table.sessions.get_mut(&session_handle).filter(|s| s.lifetime.same(&lifetime) && !lifetime.closed()) else { return (2, HashMap::new()) };
            if let Some(old) = s.grab.replace(grab.clone()) {
                old.close();
            }
            s.bound.clear();
            (s.app.clone(), s.lifetime.forwarded())
        };
        if let Some(done) = sending {
            _ = done.recv().await;
        }
        let get = |props: &HashMap<String, OwnedValue>, k: &str| props.get(k).and_then(|v| String::try_from(v.try_clone().ok()?).ok()).unwrap_or_default();
        let wanted: Vec<Wanted> = shortcuts.iter().map(|(id, props)| Wanted { id: id.clone(), description: get(props, "description"), keys: trigger(&get(props, "preferred_trigger")) }).collect();
        let known = !app.is_empty() && blocking::unblock(load_allowed).await.get(&app) == Some(&wanted);
        if !known {
            // Probe on a connection Close or rebind can interrupt, and
            // let the keys go before asking the person.
            let (probing, mut probe) = (grab.clone(), wanted.clone());
            let (table, name) = (self.sessions.0.clone(), app.clone());
            let (name, free) = blocking::unblock(move || {
                let ok = probing.take(&table, &mut probe).is_ok();
                probing.interrupt();
                (crate::app_name(&name), probe.iter().map(|w| ok && w.keys.is_some()).collect::<Vec<_>>())
            })
            .await;
            if grab.closed() {
                return (2, HashMap::new());
            }
            let yes = grab
                .question
                .ask(server, &handle, &self.to_ui, |reply| {
                    ToUi::Shortcuts(Ask { request: handle.to_string(), parent: parent_window, app: name, rows: wanted.iter().cloned().zip(free).collect(), reply })
                })
                .await;
            if grab.closed() {
                return (2, HashMap::new());
            }
            if yes != Some(true) {
                return (1, HashMap::new());
            }
            if !app.is_empty() {
                let (approved, binding) = (wanted.clone(), grab.clone());
                let (sessions, path) = (self.sessions.clone(), session_handle.clone());
                blocking::unblock(move || sessions.remember(path, binding, app, approved)).await;
            }
        }
        if lifetime.closed() || grab.closed() {
            return (2, HashMap::new());
        }
        let (table, taking) = (self.sessions.0.clone(), grab.clone());
        let (bound, client) = blocking::unblock(move || {
            let mut bound = wanted;
            let client = taking.take(&table, &mut bound);
            (bound, client)
        })
        .await;
        let mut table = self.sessions.0.lock().unwrap();
        if grab.closed() || table.handed_over.is_some() {
            grab.close();
            return (2, HashMap::new());
        }
        let session = table.sessions.get_mut(&session_handle).filter(|s| s.current(&grab));
        let (Some(s), Ok(client)) = (session, client) else {
            grab.close();
            return (2, HashMap::new());
        };
        if bound.iter().any(|w| w.keys.is_some()) {
            if let Err(e) = self.sessions.listen(conn.clone(), session_handle, grab.clone(), Some(client)) {
                tracing::warn!("portal: couldn't listen for shortcuts: {e}");
                grab.close();
                return (2, HashMap::new());
            }
        } else {
            grab.close();
        }
        s.bound = bound;
        (0, results(&s.bound))
    }

    async fn list_shortcuts(&self, _handle: OwnedObjectPath, session_handle: OwnedObjectPath, #[zbus(header)] header: zbus::message::Header<'_>) -> (u32, HashMap<String, OwnedValue>) {
        let Some(lifetime) = self.sessions.verified(&session_handle, header).await else { return (2, HashMap::new()) };
        match self.sessions.0.lock().unwrap().sessions.get(&session_handle).filter(|s| s.lifetime.same(&lifetime) && !lifetime.closed()) {
            Some(s) => (0, results(&s.bound)),
            None => (2, HashMap::new()),
        }
    }

    #[zbus(signal)]
    async fn activated(emitter: &SignalEmitter<'_>, session_handle: OwnedObjectPath, shortcut_id: &str, timestamp: u64, options: HashMap<String, OwnedValue>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deactivated(emitter: &SignalEmitter<'_>, session_handle: OwnedObjectPath, shortcut_id: &str, timestamp: u64, options: HashMap<String, OwnedValue>) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

/// The question on screen.
pub struct Dialog {
    answer: Answer<bool>,
    app: String,
    rows: Vec<(Wanted, bool)>,
}

fn body(app: &str) -> String {
    if app.is_empty() {
        olo_kit::words::tr("An app wants these shortcuts to work even when you’re using another app.").to_owned()
    } else {
        olo_kit::tr!("“{}” wants these shortcuts to work even when you’re using another app.", app)
    }
}

fn height(ask: &Ask) -> f32 {
    let text = m::LABEL_ROW + m::TIGHT + paragraph_height(&body(&ask.app), COLUMN) + m::SPACING;
    let rows = ask.rows.len() as f32 * m::LABEL_ROW;
    (2.0 * m::WINDOW_INSET + text + rows + m::SPACING + m::CONTROL_HEIGHT + m::WINDOW_INSET).ceil()
}

pub fn open(ask: Ask) -> WindowHandle<Dialog> {
    let options = ui::over(WindowOptions::alert("Keyboard Shortcuts", WIDTH, height(&ask)), &ask.parent);
    ui::open(options, move |_| Dialog { answer: Answer::new(ask.reply, false), app: ask.app, rows: ask.rows })
}

impl Dialog {
    fn finish(&mut self, yes: bool, cx: &mut Cx<Self>) {
        self.answer.give(yes);
        cx.close_window();
    }
}

impl View for Dialog {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // Each shortcut: what it does, and its keys at the right (as
        // menus show them; or why it has none).
        let profile = olo_kit_base::keys::profile();
        let rows: Vec<(String, String, bool)> = self
            .rows
            .iter()
            .map(|(w, free)| {
                let keys = match (&w.keys, free) {
                    (Some(k), true) => k.parse::<Chord>().map(|c| c.label_in(&profile)).unwrap_or_default(),
                    (Some(_), false) => olo_kit::words::tr("Keys in use").to_owned(),
                    (None, _) => olo_kit::words::tr("No keys").to_owned(),
                };
                let what = if w.description.is_empty() { w.id.clone() } else { w.description.clone() };
                (what, keys, w.keys.is_some() && *free)
            })
            .collect();
        let n = rows.len();
        let look = style::key(&rows);
        let list = canvas(move |g, b| {
            let p = theme::palette();
            let font = style::ui_font(FontWeight::NORMAL);
            for (i, (what, keys, usable)) in rows.iter().enumerate() {
                let top = b.top() + px(i as f32 * m::LABEL_ROW);
                let mid = top + px(m::LABEL_ROW / 2.0);
                let keys_w = if *usable { px(style::key_combo_column_width(keys)) } else { style::text_width(keys.clone(), style::PLAIN_SIZE, font.clone()) };
                style::label_fit(g, b.left(), mid, Align::Left, what.clone(), style::PLAIN_SIZE, font.clone(), style::c(p.panel_text), (b.size.width - keys_w - px(m::SPACING)).max(px(0.0)));
                if *usable {
                    style::key_combo_column(g, point(b.right(), mid), keys, style::c(p.panel_text));
                } else {
                    style::label(g, b.right(), mid, Align::Right, keys.clone(), style::PLAIN_SIZE, font.clone(), style::disabled_text(&p));
                }
                let row = Bounds { origin: point(b.left(), top), size: size(b.size.width, px(m::LABEL_ROW)) };
                olo_kit::agent::record(g, olo_kit::agent::Node::label(olo_kit::tr!("{}: {}", what, keys), row));
            }
        })
        .paint_key(look)
        .w_full()
        .h(px(n as f32 * m::LABEL_ROW));
        let no = Button::new("Don’t Allow").on_click(cx.listener(|d: &mut Dialog, _: &ClickEvent, cx| d.finish(false, cx)));
        // (Return allows: the default button. Escape doesn't.)
        let yes = Button::new("Allow").default(true).on_click(cx.listener(|d: &mut Dialog, _: &ClickEvent, cx| d.finish(true, cx)));
        div()
            .size_full()
            .on_window_key_down(cx.listener(|d: &mut Dialog, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    d.finish(false, cx);
                }
            }))
            .child(
                AlertFrame::new(ICON)
                    .child(alert_title("Allow Keyboard Shortcuts?"))
                    .child(div().mt(px(m::TIGHT)).child(paragraph(body(&self.app))))
                    .child(div().mt(px(m::SPACING)).child(list))
                    .child(div().flex_1())
                    .child(button_row().child(no).child(yes)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_permission_translates_the_request_and_keeps_the_apps_descriptions() {
        crate::test_language::in_language("de", || {
            let mut lint = olo_kit::lint::Lint::new();
            let options = WindowOptions::alert("Keyboard Shortcuts", WIDTH, 300.);
            let shown = lint.trees(&options, |_| Dialog {
                answer: Answer::new(async_channel::bounded(1).0, false),
                app: "Studio".into(),
                rows: vec![(Wanted { id: "a".into(), description: "Open".into(), keys: Some("Ctrl+O".into()) }, false), (Wanted { id: "b".into(), description: "Save".into(), keys: None }, false)],
            });
            let names: Vec<_> = shown[0].1.iter().filter_map(|n| n.name.as_deref()).collect();
            assert!(names.contains(&"Tastenkürzel erlauben?"), "{names:?}");
            assert!(names.iter().any(|name| name.contains("Studio") && name.contains("möchte")), "{names:?}");
            assert!(names.contains(&"Open: Bereits belegt") && names.contains(&"Save: Keine Tasten"), "{names:?}");
        });
    }

    #[test]
    fn triggers() {
        assert_eq!(trigger("CTRL+SHIFT+a").as_deref(), Some("Ctrl+Shift+A"));
        assert_eq!(trigger("LOGO+F12").as_deref(), Some("Cmd+F12"));
        assert_eq!(trigger("ALT+Page_Up").as_deref(), Some("Alt+PageUp"));
        assert_eq!(trigger("CTRL+ALT+space").as_deref(), Some("Ctrl+Alt+Space"));
        assert_eq!(trigger("").as_deref(), None);
        assert_eq!(trigger("HYPER+x").as_deref(), None);
    }
}
