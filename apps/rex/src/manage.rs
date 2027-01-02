//! The manage socket: what Olo Rex Client says of its hosts to another
//! program, and what that program asks of it (`olo-rex-manage` has the
//! words, and why: host management is in Preferences ▸ Olo Rex Client,
//! which is another program than the one that holds the connections).
//!
//! A client says which pages it shows; each is said at once as it
//! stands and again when it stands otherwise ([`changed`], called where
//! the app's own windows are told to draw again). A page nobody shows is
//! not worked out, and nothing is said while nothing changes: what was
//! last said to a connection is kept, and the same again is not sent.
//!
//! What is asked ([`olo_rex_manage::Do`]) is done on the app's own
//! thread, as a window's button does it ([`Asked`], through the kit's
//! proxy): it opens windows and reads what they read. How it went is
//! told to the connection that asked, by the id it gave: `done` once it
//! is taken up, and `failed` or `said` when the hub has more to say of
//! it (a [`Feedback`] of this connection's, as a window has its own).
//!
//! Only this account's programs are answered (`SO_PEERCRED`, and the
//! socket is the account's alone).
//!
//! Every client answers at a name of its own ([`spawn`]), for the windows
//! of Preferences it opens. The one that serves the desktop answers at the
//! ordinary name too ([`serve_desktop`]).

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use olo_rex_manage::{Access, Ask, Diagnostics, Do, Hosts, Page, Ports, Step, Tell};
use olo_rex_panels::{
    account_panel::AccountDo,
    carry::CarryAction,
    host_panel::{HostDo, HostRequest},
    records::{BackupRestoreDo, PageAction, RestoreTarget},
    repos_panel::ReposAsk,
};
use olo_sync::Mutex;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::UnixStream,
    sync::{Notify, mpsc},
};

use crate::{
    hub::{HostConnState, RexHub},
    panels,
    ui::Feedback,
};

/// The most one request can be, as a line of JSON.
const LONGEST_ASK: usize = 64 * 1024;
/// How many clients are answered at once: Preferences, and an agent or
/// two.
const MOST_CLIENTS: usize = 16;

struct Conn {
    shows: BTreeSet<Page>,
    /// What each page was last said as, to this connection.
    said: HashMap<Page, String>,
    pages: SeenPages,
    // Receiving the broadcast is not the same as opening a comparison.
    comparison: Option<(String, u64)>,
    opened: u64,
    carry_epoch: u64,
    tx: mpsc::UnboundedSender<String>,
}

/// An older Preferences sent only the button action. Remember whether
/// this connection could have shown two hosts or two pending alerts.
#[derive(Default)]
struct SeenKey {
    first: Option<String>,
    ambiguous: bool,
}

impl SeenKey {
    fn saw(&mut self, key: &str) {
        if let Some(first) = &self.first {
            self.ambiguous |= first != key;
        } else {
            self.first = Some(key.to_owned());
        }
    }

    fn only(&self) -> Option<&str> {
        self.first.as_deref().filter(|key| !key.is_empty() && !self.ambiguous)
    }
}

#[derive(Default)]
struct SeenPages {
    controls: SeenKey,
    controls_notice: bool,
    first_screen_operation: u64,
    account: SeenKey,
    // Without a generation an older request can only refer to the
    // first instance of that saved key on this connection.
    host_instances: HashMap<String, u64>,
    carry: SeenKey,
    restore: SeenKey,
    question: SeenKey,
    restore_page: Option<RestoreTarget>,
}

impl SeenPages {
    fn saw_controls(&mut self, key: &str, instance: u64, operation: u64) {
        self.controls.saw(key);
        if self.first_screen_operation == 0 {
            self.first_screen_operation = operation;
        }
        self.saw_host(key, instance);
    }

    fn saw_account(&mut self, key: &str, instance: u64) {
        self.account.saw(key);
        self.saw_host(key, instance);
    }

    fn saw_carry(&mut self, key: &str, instance: u64) {
        self.carry.saw(key);
        self.saw_host(key, instance);
    }

    fn saw_restore(&mut self, key: &str, instance: u64) {
        self.restore.saw(key);
        self.saw_host(key, instance);
    }

    fn saw_host(&mut self, key: &str, instance: u64) {
        if instance != 0 && self.host_instances.len() < olo_screen_pane::rex_sock::MAX_HOSTS {
            self.host_instances.entry(key.to_owned()).or_insert(instance);
        }
    }

    fn first_instance(&self, key: &str) -> u64 {
        self.host_instances.get(key).copied().unwrap_or_default()
    }

    // A later page cannot tell us which button was pressed. Bind
    // older requests before they enter the UI queue.
    fn bind(&mut self, what: &mut Do, opening_instance: u64) -> bool {
        match what {
            Do::ShowHost { host: Some(key), .. } => {
                // Reselecting a host restores the page. Keep the
                // target history that protects earlier clicks.
                self.controls_notice = false;
                self.saw_controls(key, opening_instance, 0);
            }
            Do::Host(value) if value.get("action").is_none() => {
                if let Ok(action) = serde_json::from_value::<HostDo>(value.clone())
                    && action.needs_target()
                {
                    let Some(key) = self.controls.only() else { return false };
                    let host_instance_id = self.first_instance(key);
                    if host_instance_id == 0 {
                        return false;
                    }
                    // An unkeyed Cancel can only address the first job this
                    // connection saw. A new installation has its own ID.
                    let screen_operation = if matches!(action, HostDo::ScreensCancel) { self.first_screen_operation } else { 0 };
                    *value = serde_json::to_value(HostRequest { host_key: key.to_owned(), host_instance_id, screen_operation, action }).unwrap_or_default();
                }
            }
            Do::ShowAccount { host: Some(key) } => self.saw_account(key, opening_instance),
            Do::ShowCarry { host: Some(key) } => self.saw_carry(key, opening_instance),
            Do::ShowBackupRestore { host: Some(key) } => self.saw_restore(key, opening_instance),
            Do::Account(value) if value.get("run").is_some() || value.is_string() => {
                if let Some(host) = self.account.only()
                    && let Ok(action) = serde_json::from_value::<AccountDo>(value.clone())
                {
                    *value = serde_json::to_value(action.on_host(host, self.first_instance(host))).unwrap_or_default();
                }
            }
            Do::Repos(value) if value.as_str() == Some("clone") => {
                if let Some(host) = self.account.only() {
                    *value = serde_json::to_value(ReposAsk::CloneOn { host: host.to_owned(), host_instance_id: self.first_instance(host) }).unwrap_or_default();
                }
            }
            // The first keyed clients included the host but not the
            // instance. Keep explicit generations exactly as sent.
            Do::Account(value) | Do::Repos(value) => {
                for verb in ["run_on", "on_host", "clone_on"] {
                    if let Some(action) = value.get_mut(verb)
                        && action.get("host_instance_id").is_none_or(|id| id.as_u64() == Some(0))
                        && let Some(host) = action.get("host").and_then(|v| v.as_str())
                    {
                        let instance = self.first_instance(host);
                        action["host_instance_id"] = instance.into();
                    }
                }
            }
            Do::Carry(value) => {
                if value.get("target").is_none() {
                    let Some(host) = self.carry.only() else { return false };
                    *value = serde_json::to_value(PageAction { target: host, action: value.take() }).unwrap_or_default();
                }
                if value.get("host_instance_id").is_none_or(|id| id.as_u64() == Some(0))
                    && let Some(host) = value["target"].as_str()
                {
                    let instance = self.first_instance(host);
                    if instance != 0 {
                        value["host_instance_id"] = instance.into();
                    }
                }
            }
            Do::BackupRestore(value) if value.get("target").is_none() => {
                let Some(target) = self.restore_page.as_ref().filter(|p| self.restore.only() == Some(p.host.as_str())) else { return false };
                if target.host_instance_id != self.first_instance(&target.host) {
                    return false;
                }
                if matches!(value["do"].as_str(), Some("confirm_restore" | "cancel_confirm")) {
                    if target.question.is_none() || target.question.as_deref() != self.question.only() {
                        return false;
                    }
                    self.question = SeenKey::default();
                }
                *value = serde_json::to_value(PageAction { target, action: value.take() }).unwrap_or_default();
            }
            Do::BackupRestore(value) => {
                let target = &mut value["target"];
                if target.get("host_instance_id").is_none_or(|id| id.as_u64() == Some(0))
                    && let Some(key) = target["host"].as_str()
                {
                    let instance = self.first_instance(key);
                    if instance != 0 {
                        target["host_instance_id"] = instance.into();
                    }
                }
            }
            _ => {}
        }
        true
    }
}

#[derive(Default)]
struct Server {
    conns: Mutex<HashMap<u64, Conn>>,
    // A subscription and the hub notifier can sample the same pages
    // concurrently. Order their snapshots under the connection lock.
    next_snapshot: AtomicU64,
    published: AtomicU64,
    // A deferred last-viewer release cannot dismiss a later open.
    carry_opened: AtomicU64,
    /// How many connections show a page: none, and a change is nobody's
    /// to hear of.
    showing: AtomicUsize,
    changed: Notify,
    /// The task that says what changed runs.
    telling: AtomicBool,
    /// Whose each feedback of an ask is: the connection and the ask's
    /// id, by the feedback's own number. The last few: a host's answer
    /// to something asked long ago is nobody's news.
    asks: Mutex<VecDeque<(u64, u64, u64)>>,
}

static SERVER: OnceLock<Arc<Server>> = OnceLock::new();

/// Something a page is drawn from may stand otherwise. Nothing where no
/// client shows a page.
pub fn changed() {
    if let Some(server) = SERVER.get()
        && server.showing.load(Ordering::Relaxed) > 0
    {
        server.changed.notify_one();
    }
}

/// One thing a client asked, on its way to the app's own thread.
pub struct Asked {
    conn: u64,
    id: u64,
    what: Do,
    // The socket reader supplied the target for an older Preferences.
    legacy_control: bool,
    carry: Option<CarryRequest>,
}

enum CarryRequest {
    Show { epoch: u64, instance: u64 },
    Release { opened: u64, target: (String, u64) },
}

impl Conn {
    fn leaving_carry(&mut self, server: &Server) -> Option<Asked> {
        self.carry_epoch = self.carry_epoch.wrapping_add(1);
        let target = self.comparison.take()?;
        let opened = server.carry_opened.load(Ordering::Relaxed);
        Some(Asked { conn: 0, id: 0, legacy_control: false, what: Do::ShowCarry { host: None }, carry: Some(CarryRequest::Release { opened, target }) })
    }

    fn holds(&self, key: &str, instance: u64) -> bool {
        self.shows.contains(&Page::Carry) && self.comparison.as_ref().is_some_and(|(k, i)| k == key && *i == instance)
    }
}

pub(crate) fn carry_shown(key: &str, instance: u64) -> bool {
    SERVER.get().is_some_and(|server| server.conns.lock().unwrap_or_else(|e| e.into_inner()).values().any(|c| c.holds(key, instance)))
}

pub(crate) fn carry_opened() {
    if let Some(server) = SERVER.get() {
        server.carry_opened.fetch_add(1, Ordering::Relaxed);
    }
}

fn tell(conn: u64, what: &Tell) {
    let Some(server) = SERVER.get() else { return };
    let Ok(line) = serde_json::to_string(what) else { return };
    if let Some(c) = server.conns.lock().unwrap_or_else(|e| e.into_inner()).get(&conn) {
        let _ = c.tx.send(line);
    }
}

// Older Preferences cannot show a failed request on the Host page.
// Warn only that connection. A disconnect could close other windows
// and lose replies to work already approved.
fn refuse_unbound_control(conn: u64, id: u64) {
    let Some(server) = SERVER.get() else { return };
    let (title, why) = crate::asks::account_changed();
    let mut conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = conns.get_mut(&conn) else { return };
    if let Ok(failed) = serde_json::to_string(&Tell::Failed { id, title, why }) {
        let _ = c.tx.send(failed);
    }
    if c.shows.contains(&Page::Host) && !c.pages.controls_notice {
        c.pages.controls_notice = true;
        c.said.remove(&Page::Host);
        let notice = Tell::Host(serde_json::json!({"requires_bound_controls":true}));
        if let Ok(line) = serde_json::to_string(&notice) {
            let _ = c.tx.send(line);
        }
    }
}

/// A feedback of the ask `id` of connection `conn`: what the hub says of
/// it goes to that connection ([`heard`]).
fn feedback(conn: u64, id: u64) -> Feedback {
    let fb = Feedback::for_manage();
    if let Some(server) = SERVER.get() {
        let mut asks = server.asks.lock().unwrap_or_else(|e| e.into_inner());
        if asks.len() >= 64 {
            asks.pop_front();
        }
        asks.push_back((fb.serial(), conn, id));
    }
    fb
}

/// What the hub said of an ask, by its feedback's number: a problem
/// (`title`, and `why` where there is more), or a word of how it went.
pub fn heard(serial: u64, said: Result<String, (String, Option<String>)>) {
    let Some(server) = SERVER.get() else { return };
    let whose = server.asks.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(s, ..)| *s == serial).map(|(_, conn, id)| (*conn, *id));
    let Some((conn, id)) = whose else { return };
    match said {
        Ok(text) => tell(conn, &Tell::Said { id, text }),
        Err((title, why)) => tell(conn, &Tell::Failed { id, title, why }),
    }
}

/// What was asked of a host's page isn't one of its words (an agent's,
/// written by hand; or a pane of another build than this app).
fn not_understood(why: &serde_json::Error) -> (String, Option<String>) {
    ("not understood".into(), Some(why.to_string()))
}

/// No far host of the hub's by that key (none given: said so too).
fn no_host_said(host: Option<&str>) -> (String, Option<String>) {
    (olo_kit::tr!("No host “{}”", host.unwrap_or_default()).to_string(), None)
}

impl Asked {
    // Opening and closing run on the app thread. Never hold the client
    // list while taking a host or comparison lock.
    fn show_carry(&self, hub: &Arc<RexHub>, key: Option<&str>) -> crate::asks::Went {
        let Some(server) = SERVER.get() else { return Err(crate::asks::account_changed()) };
        let current = crate::carry::comparison();
        let (epoch, instance) = match &self.carry {
            Some(CarryRequest::Release { opened, target }) => {
                if *opened == server.carry_opened.load(Ordering::Relaxed) && current.as_ref() == Some(target) && !carry_shown(&target.0, target.1) {
                    crate::carry::close();
                }
                return Ok(());
            }
            Some(CarryRequest::Show { epoch, instance }) => (*epoch, *instance),
            None => return Err(crate::asks::account_changed()),
        };
        {
            let mut conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
            let Some(owner) = conns.get_mut(&self.conn).filter(|c| c.carry_epoch == epoch) else { return Err(crate::asks::account_changed()) };
            if key.is_none() && owner.comparison.take() != current {
                return Ok(());
            }
            if let Some((active, id)) = current.as_ref()
                && key != Some(active.as_str())
                && conns.iter().any(|(other, c)| *other != self.conn && c.holds(active, *id))
            {
                if key.is_none() {
                    return Ok(());
                }
                // The blocked viewer retains its prior target until
                // the switch succeeds or it leaves.
                return Err((olo_kit::words::tr("Another client is comparing agent settings. Close that comparison, then try again.").into(), None));
            }
        }
        let Some(key) = key else { return crate::asks::show_carry(hub, None) };
        crate::carry::open(hub, key, Some(instance))?;
        // A window can close while its request waits on the app thread.
        // Register only the accepted host and the same subscription.
        {
            let mut conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(owner) = conns.get_mut(&self.conn).filter(|c| c.carry_epoch == epoch) {
                owner.comparison = Some((key.to_owned(), instance));
                owner.opened = server.carry_opened.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                return Ok(());
            }
        }
        if !carry_shown(key, instance) {
            crate::carry::close();
        }
        Err(crate::asks::account_changed())
    }

    /// Done, on the app's own thread.
    pub fn go(&self, hub: &Arc<RexHub>) {
        let (conn, id) = (self.conn, self.id);
        let known = |host: &str| hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.contains_key(host);
        let no_host = |host: &str| Err((olo_kit::tr!("No host “{}”", host).to_string(), None));
        let went: Result<(), (String, Option<String>)> = match &self.what {
            Do::Connect { host } if known(host) => {
                hub.connect_host(host);
                Ok(())
            }
            Do::Disconnect { host } if known(host) => {
                hub.disconnect_host(host);
                Ok(())
            }
            Do::Connect { host } | Do::Disconnect { host } => no_host(host),
            Do::Forward { host, port, keep } => {
                let session = hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host).filter(|h| !h.is_local).and_then(|h| h.session_summaries.first().map(|s| s.session_id.clone()));
                match session {
                    Some(session) if *port > 0 => {
                        hub.add_local_forward(host, &session, "127.0.0.1".to_owned(), *port, 0, false, *keep, feedback(conn, id));
                        Ok(())
                    }
                    Some(_) => Err((olo_kit::words::tr("Couldn’t forward the port").into(), Some(olo_kit::words::tr("A port is a number from 1 to 65535.").into()))),
                    None => Err((
                        olo_kit::words::tr("Couldn’t forward the port").into(),
                        Some(olo_kit::words::tr("That host has no session to forward through. Connect to it and open a session first.").into()),
                    )),
                }
            }
            Do::KeepForward { id: forward, keep } => {
                hub.set_forward_kept(forward, *keep);
                Ok(())
            }
            Do::StopForward { id: forward } => {
                hub.remove_forward(forward);
                Ok(())
            }
            Do::OpenPort(kind) => {
                match kind {
                    olo_rex_manage::PortKind::Listening { port, here: true, .. } => hub.open_local_port(*port, feedback(conn, id)),
                    olo_rex_manage::PortKind::Listening { host_key, session_id, port, here: false } => {
                        hub.add_local_forward(host_key, session_id, "127.0.0.1".to_owned(), *port, 0, true, false, feedback(conn, id))
                    }
                    olo_rex_manage::PortKind::Forwarded { local_port, .. } => hub.open_local_port(*local_port, feedback(conn, id)),
                }
                Ok(())
            }
            Do::Tailscale(action) => {
                use crate::tailscale::Action;
                use olo_rex_manage::Tailscale;
                let action = match action {
                    Tailscale::Enable => Action::Enable,
                    Tailscale::Disable => Action::Disable,
                    Tailscale::Login => Action::Login,
                    Tailscale::OpenLink(page) => Action::OpenLink(page.clone()),
                };
                hub.change_tailscale("local", action, feedback(conn, id));
                Ok(())
            }
            Do::Open { window, host } => {
                if crate::ui::open_for_manage(hub, *window, host.as_deref()) {
                    Ok(())
                } else {
                    Err((olo_kit::words::tr("Couldn’t open that").into(), Some(olo_kit::words::tr("Olo Rex Client has no such window for this host.").into())))
                }
            }
            Do::ReloadServer { host } if known(host) => {
                hub.reload_server_config(host, feedback(conn, id));
                Ok(())
            }
            Do::ReloadServer { host } => no_host(host),
            Do::ShowHost { host, tab } => {
                if crate::ui::show_host(hub, host.as_deref(), tab.as_deref()) {
                    Ok(())
                } else {
                    no_host(host.as_deref().unwrap_or_default())
                }
            }
            Do::Host(what) if what.get("action").is_some() => match serde_json::from_value::<HostRequest>(what.clone()) {
                Ok(request) => match crate::host::host_request_if_current(hub, request) {
                    Some(result) => result.map_err(|why| (why, None)),
                    None if self.legacy_control => return refuse_unbound_control(conn, id),
                    None => Err(crate::asks::account_changed()),
                },
                Err(e) => Err(not_understood(&e)),
            },
            Do::Host(what) => match serde_json::from_value::<HostDo>(what.clone()) {
                Ok(action) if action.needs_target() => Err(crate::asks::account_changed()),
                Ok(what) => {
                    crate::ui::host_do(hub, what);
                    Ok(())
                }
                Err(e) => Err(not_understood(&e)),
            },
            Do::ShowServer { host, update } => {
                if crate::ui::show_server(hub, host.as_deref(), *update) {
                    Ok(())
                } else {
                    Err((
                        olo_kit::words::tr("Couldn’t open that").into(),
                        Some(olo_kit::words::tr("That host’s Rex server can’t be looked after from here: it isn’t reached over SSH as an account.").into()),
                    ))
                }
            }
            Do::Server(what) => match serde_json::from_value::<olo_rex_panels::server_panel::ServerAsk>(what.clone()) {
                Ok(what) => {
                    crate::ui::server_ask(hub, what);
                    Ok(())
                }
                Err(e) => Err(not_understood(&e)),
            },
            // The app's other windows of a host, which are Preferences'
            // now (`asks`).
            Do::ShowAccount { host } => crate::asks::show_account(hub, host.as_deref()).then_some(()).ok_or_else(|| no_host_said(host.as_deref())),
            Do::Account(what) => match serde_json::from_value(what.clone()) {
                Ok(what) => crate::asks::account_do(hub, what),
                Err(e) => Err(not_understood(&e)),
            },
            Do::ShowCarry { host } => self.show_carry(hub, host.as_deref()),
            Do::Carry(what) => match serde_json::from_value::<CarryAction>(what.clone()) {
                Ok(request) => crate::asks::carry_ask(hub, &request.target, request.host_instance_id, request.action),
                Err(e) => Err(not_understood(&e)),
            },
            Do::Repos(what) => match serde_json::from_value(what.clone()) {
                Ok(what) => crate::asks::repos_ask(hub, what),
                Err(e) => Err(not_understood(&e)),
            },
            Do::Setup(what) => match serde_json::from_value(what.clone()) {
                Ok(what) => crate::asks::setup_ask(hub, what),
                Err(e) => Err(not_understood(&e)),
            },
            Do::ShowMove { host } => {
                if crate::asks::show_move(hub, host.as_deref()) {
                    Ok(())
                } else {
                    Err((
                        olo_kit::words::tr("Couldn’t move that account").into(),
                        Some(olo_kit::words::tr("An account is moved from a host reached over SSH, with another such host connected to move it to.").into()),
                    ))
                }
            }
            Do::Move(what) => match serde_json::from_value(what.clone()) {
                Ok(what) => {
                    crate::asks::move_do(hub, what);
                    Ok(())
                }
                Err(e) => Err(not_understood(&e)),
            },
            Do::ShowBackupRestore { host } => crate::backup::show_restore(hub, host.as_deref()).then_some(()).ok_or_else(|| no_host_said(host.as_deref())),
            Do::BackupRestore(what) => match serde_json::from_value::<PageAction<RestoreTarget, BackupRestoreDo>>(what.clone()) {
                Ok(request) => crate::backup::restore_do(hub, request.target, request.action).then_some(()).ok_or_else(crate::asks::account_changed),
                Err(e) => Err(not_understood(&e)),
            },
        };
        match went {
            Ok(()) => tell(conn, &Tell::Done { id }),
            Err((title, why)) => tell(conn, &Tell::Failed { id, title, why }),
        }
        // (What it did shows on the pages: said now, not at the hub's
        // next word of something else.)
        changed();
    }
}

fn wire_light(light: panels::Light) -> olo_rex_manage::Light {
    match light {
        panels::Light::On => olo_rex_manage::Light::On,
        panels::Light::Waiting => olo_rex_manage::Light::Waiting,
        panels::Light::Down => olo_rex_manage::Light::Down,
        panels::Light::Off => olo_rex_manage::Light::Off,
    }
}

fn wire_kind(kind: &panels::PortKind) -> olo_rex_manage::PortKind {
    match kind.clone() {
        panels::PortKind::Listening { host_key, session_id, port, here } => olo_rex_manage::PortKind::Listening { host_key, session_id, port, here },
        panels::PortKind::Forwarded { id, local_port, failed } => olo_rex_manage::PortKind::Forwarded { id, local_port, failed },
    }
}

/// The hosts as they stand.
pub fn hosts(hub: &RexHub, waits_for_agent: &dyn Fn(&str) -> bool) -> Hosts {
    Hosts {
        rows: panels::host_rows(hub, waits_for_agent)
            .into_iter()
            .map(|h| olo_rex_manage::HostRow {
                far: !h.local,
                sessions: h.sessions,
                forwards: Some(h.forwards),
                key: h.key,
                name: h.name,
                address: h.address,
                light: wire_light(h.light),
                state: h.state,
                trouble: h.trouble,
                local: h.local,
                connects: h.connects,
                disconnects: h.disconnects,
                managed: h.managed,
                line: h.line,
            })
            .collect(),
    }
}

/// The ports as they stand, and the hosts one can be forwarded from.
pub fn ports(hub: &RexHub) -> Ports {
    let rows = panels::port_rows(hub)
        .into_iter()
        .map(|p| olo_rex_manage::PortRow {
            kind: wire_kind(&p.kind),
            port: p.port,
            here: p.here,
            program: p.program,
            host: p.host,
            made: p.made,
            kept: p.kept,
            light: wire_light(p.light),
            state: p.state,
            line: p.line,
            trouble: p.trouble,
        })
        .collect();
    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let from = st
        .host_order
        .iter()
        .filter_map(|k| st.hosts.get(k))
        .filter(|h| !h.is_local && !h.session_summaries.is_empty())
        .map(|h| (h.key.clone(), if h.label.is_empty() { h.endpoint_raw.clone() } else { h.label.clone() }))
        .collect();
    Ports { rows, from }
}

/// Remote access to this computer's own server, as it stands.
pub fn access(hub: &RexHub) -> Access {
    use olo_rex_manage::Light;
    let (status, connected) = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let h = st.hosts.get("local");
        (h.and_then(|x| x.tailscale.clone()), h.is_some_and(|x| x.conn_state == HostConnState::Connected))
    };
    let status = status.as_ref().filter(|_| connected);
    let step = panels::step_of(status);
    let on = status.is_some_and(|s| matches!(s.state.as_str(), "starting" | "needs_login" | "running" | "connected" | "needs_machine_auth" | "stopping"));
    let (light, stands): (Light, String) = match &step {
        // (The address is in the group below: not said twice.)
        Step::Pair(_) => (Light::On, olo_kit::words::tr("Your other devices on Tailscale can reach these sessions.").into()),
        Step::SignIn(_) => (Light::Waiting, olo_kit::words::tr("Waiting for you to sign in…").into()),
        Step::Off if !connected => (Light::Down, crate::tailscale::state_line(status, connected)),
        Step::Off if status.is_some_and(|s| matches!(s.state.as_str(), "starting" | "running" | "connected" | "stopping")) => (Light::Waiting, crate::tailscale::state_line(status, connected)),
        Step::Off => (Light::Off, crate::tailscale::state_line(status, connected)),
    };
    Access { known: status.is_some(), on, light, stands, step }
}

/// What the app and this computer's own server are.
pub fn diagnostics(hub: &RexHub, agent: &olo_rex_client::AgentStatus) -> Diagnostics {
    let (rows, version_info, debug_info) = panels::diagnostics_rows(hub, agent);
    Diagnostics { rows: rows.into_iter().map(|(label, value)| (olo_kit::words::tr(label).to_owned(), value)).collect(), version_info, debug_info }
}

fn page_now(hub: &Arc<RexHub>, page: Page) -> Tell {
    match page {
        Page::Hosts => Tell::Hosts(hosts(hub, &|endpoint| crate::ui::waits_for_agent(endpoint))),
        Page::Ports => Tell::Ports(ports(hub)),
        Page::Access => Tell::Access(access(hub)),
        Page::Diagnostics => Tell::Diagnostics(diagnostics(hub, &crate::ui::ssh_agent())),
        // (The app's own records, as they are: `olo-rex-panels` draws them.)
        Page::Host => Tell::Host(crate::ui::host_page(hub).and_then(|page| serde_json::to_value(page).ok()).unwrap_or_default()),
        Page::Server => Tell::Server(crate::server::current().and_then(|managed| serde_json::to_value(managed).ok()).unwrap_or_default()),
        Page::Account => Tell::Account(crate::asks::account_page(hub)),
        Page::Carry => Tell::Carry(crate::asks::carry_page()),
        Page::Repos => Tell::Repos(crate::asks::repos_page(hub)),
        Page::Setup => Tell::Setup(crate::asks::setup_page()),
        Page::Move => Tell::Move(crate::asks::move_page()),
        Page::BackupRestore => Tell::BackupRestore(crate::backup::restore_page().and_then(|p| serde_json::to_value(p).ok()).unwrap_or_default()),
    }
}

/// Each page some connection shows, worked out once, and said to each
/// connection that shows it and was last told otherwise.
fn say_pages(server: &Server, hub: &Arc<RexHub>) {
    say_current(server, |page| page_now(hub, page));
}

fn say_current(server: &Server, current: impl Fn(Page) -> Tell) {
    let (snapshot, wanted) = {
        let conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
        let wanted: BTreeSet<Page> = conns.values().flat_map(|c| c.shows.iter().copied()).collect();
        (server.next_snapshot.fetch_add(1, Ordering::Relaxed), wanted)
    };
    // (Worked out with no lock of this module's held: the hub's own are
    // taken there.)
    let mut screens = None;
    let mut account = None;
    let mut carry = None;
    let mut restore = None;
    let now: Vec<(Page, String)> = wanted
        .into_iter()
        .filter_map(|page| {
            let tell = current(page);
            match &tell {
                Tell::Host(value) => {
                    let shown = &value["shown"];
                    screens = shown["key"].as_str().map(|key| (key.to_owned(), shown["host_instance_id"].as_u64().unwrap_or_default(), shown["screen_operation"].as_u64().unwrap_or_default()));
                }
                Tell::Account(value) => {
                    let shown = &value["shown"];
                    account = shown["key"].as_str().map(|key| (key.to_owned(), shown["host_instance_id"].as_u64().unwrap_or_default()));
                }
                Tell::Carry(value) => carry = value["key"].as_str().map(|key| (key.to_owned(), value["host_instance_id"].as_u64().unwrap_or_default())),
                Tell::BackupRestore(value) => {
                    // Read the identity from the very page being sent.
                    // The manager may already have received another.
                    restore = value["host_key"].as_str().map(|host| RestoreTarget {
                        host: host.to_owned(),
                        host_instance_id: value["host_instance_id"].as_u64().unwrap_or_default(),
                        snapshot: value["selected_snapshot"].as_str().map(str::to_owned),
                        dir: value["dir"].as_str().unwrap_or_default().to_owned(),
                        question: value["confirm_replace"]["question"].as_str().map(str::to_owned),
                    });
                }
                _ => {}
            }
            serde_json::to_string(&tell).ok().map(|line| (page, line))
        })
        .collect();
    let mut conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
    if server.published.load(Ordering::Relaxed) > snapshot {
        return;
    }
    server.published.store(snapshot, Ordering::Relaxed);
    for conn in conns.values_mut() {
        for (page, line) in &now {
            if *page == Page::Host && conn.pages.controls_notice {
                continue;
            }
            if conn.shows.contains(page) && conn.said.get(page) != Some(line) {
                match *page {
                    Page::Host => {
                        if let Some((key, instance, operation)) = &screens {
                            conn.pages.saw_controls(key, *instance, *operation);
                        }
                    }
                    Page::Account => {
                        if let Some((key, instance)) = &account {
                            conn.pages.saw_account(key, *instance);
                        }
                    }
                    Page::Carry => {
                        if let Some((key, instance)) = &carry {
                            conn.pages.saw_carry(key, *instance);
                        }
                    }
                    Page::BackupRestore => {
                        conn.pages.restore_page = restore.clone();
                        if let Some(target) = &restore {
                            conn.pages.saw_restore(&target.host, target.host_instance_id);
                            if let Some(question) = &target.question {
                                conn.pages.question.saw(question);
                            }
                        }
                    }
                    _ => {}
                }
                conn.said.insert(*page, line.clone());
                let _ = conn.tx.send(line.clone());
            }
        }
    }
}

/// The pages that are of one thing the app holds while they are shown
/// (a host, its server as root, its account, its agent settings, a host
/// being set up, a move), and what lets go of each.
fn held(page: Page) -> Option<Do> {
    Some(match page {
        Page::Host => Do::ShowHost { host: None, tab: None },
        Page::Server => Do::ShowServer { host: None, update: false },
        Page::Account => Do::ShowAccount { host: None },
        Page::Carry => return None, // Each window releases its own comparison.
        // (Back to the form: work that changes nothing on the host is
        // ended; a step being carried out is let finish.)
        Page::Setup => Do::Setup(serde_json::json!({"do": "back"})),
        Page::Move => Do::ShowMove { host: None },
        Page::BackupRestore => Do::ShowBackupRestore { host: None },
        Page::Hosts | Page::Ports | Page::Access | Page::Diagnostics | Page::Repos => return None,
    })
}

/// Which of the held pages some connection shows.
fn of_a_host(server: &Server) -> BTreeSet<Page> {
    let conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
    conns.values().flat_map(|c| c.shows.iter().copied()).filter(|page| held(*page).is_some()).collect()
}

/// The held pages that were shown (`before`) and no longer are by any
/// connection: the app lets go of what each was of, as it did when its
/// own window of it closed (a host, and root's connection to it; a move
/// not yet agreed to). (Nobody's ask: it is answered to no connection.)
fn let_go(server: &Server, before: BTreeSet<Page>, carry: &Arc<dyn Fn(Asked) + Send + Sync>) {
    let now = of_a_host(server);
    for what in before.difference(&now).filter_map(|page| held(*page)) {
        carry(Asked { conn: 0, id: 0, legacy_control: false, what, carry: None });
    }
}

/// Whether some connection shows `page`: a pane of Preferences has its
/// window open, or an agent follows it.
pub fn shown(page: Page) -> bool {
    SERVER.get().is_some_and(|server| server.conns.lock().unwrap_or_else(|e| e.into_inner()).values().any(|c| c.shows.contains(&page)))
}

/// Answers at this client's own name, for as long as the app runs.
pub fn spawn(hub: &Arc<RexHub>) {
    let here = hub.clone();
    // (A thread: this client's last process can still have the name, while
    // it quits.)
    let answers = move || listen(&here, &crate::alternate::endpoint(olo_rex_manage::socket_path()), true, on_the_app());
    if let Err(e) = std::thread::Builder::new().name("rex-manage".into()).spawn(answers) {
        tracing::warn!("manage socket: {e}; not served");
    }
}

/// This client answers at the ordinary name.
static DESKTOP: AtomicBool = AtomicBool::new(false);

/// Whether Preferences finds this client when a person opens it from the
/// desktop.
pub(crate) fn answers_desktop() -> bool {
    DESKTOP.load(Ordering::Acquire)
}

/// Answers at the ordinary name too, for the client that serves the
/// desktop. That name is the account's, not one display's, so a client on
/// another display can have it: this is false then, or blocks for as long as
/// that one runs (`wait`).
pub(crate) fn serve_desktop(hub: &Arc<RexHub>, wait: bool) -> bool {
    let answers = listen(hub, &olo_rex_manage::socket_path(), wait, on_the_app());
    if answers {
        DESKTOP.store(true, Ordering::Release);
    }
    answers
}

/// What is asked goes to the app's own thread, where its windows are.
fn on_the_app() -> Arc<dyn Fn(Asked) + Send + Sync> {
    Arc::new(|asked| olo_kit::proxy().send(asked))
}

/// The socket at `sock`, served: what a client asks done is given to
/// `carry`, which has it done ([`Asked::go`]) on the app's own thread.
/// False where another process answers there, or it can't be made.
fn listen(hub: &Arc<RexHub>, sock: &Path, wait: bool, carry: Arc<dyn Fn(Asked) + Send + Sync>) -> bool {
    let server = SERVER.get_or_init(Default::default).clone();
    // What changed is said by one task, however many said so meanwhile.
    if !server.telling.swap(true, Ordering::Relaxed) {
        let (s, h) = (server.clone(), hub.clone());
        hub.rt.spawn(async move {
            loop {
                s.changed.notified().await;
                say_pages(&s, &h);
            }
        });
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let here = hub.clone();
    let taken = crate::alternate::answer(&hub.rt, sock, wait, move |stream| {
        if server.conns.lock().unwrap_or_else(|e| e.into_inner()).len() < MOST_CLIENTS {
            tokio::spawn(serve(server.clone(), here.clone(), NEXT.fetch_add(1, Ordering::Relaxed), stream, carry.clone()));
        }
    });
    taken.unwrap_or_else(|e| {
        tracing::warn!("manage socket {}: {e}; not served", sock.display());
        false
    })
}

async fn serve(server: Arc<Server>, hub: Arc<RexHub>, id: u64, stream: UnixStream, carry: Arc<dyn Fn(Asked) + Send + Sync>) {
    // Only this account's own programs.
    let Ok(cred) = stream.peer_cred() else { return };
    // SAFETY: geteuid only reads this process's effective user.
    if cred.uid() != unsafe { libc::geteuid() } {
        return;
    }
    let (reading, mut writing) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    server
        .conns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, Conn { shows: BTreeSet::new(), said: HashMap::new(), pages: SeenPages::default(), comparison: None, opened: 0, carry_epoch: 0, tx });
    tell(id, &Tell::Hello { protocol: olo_rex_manage::PROTOCOL, version: env!("CARGO_PKG_VERSION").to_owned() });
    let writer = tokio::spawn(async move {
        while let Some(mut line) = rx.recv().await {
            line.push('\n');
            if writing.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let mut reader = BufReader::new(reading);
    let mut line = Vec::new();
    loop {
        // (A line at a time, and none longer than an ask is: one that
        // doesn't end within that is no client of this socket's.)
        line.clear();
        match (&mut reader).take(LONGEST_ASK as u64 + 1).read_until(b'\n', &mut line).await {
            Ok(n) if n > 0 && line.ends_with(b"\n") => {}
            _ => break,
        }
        match serde_json::from_slice::<Ask>(&line) {
            Ok(Ask::Show(pages)) => {
                let before = of_a_host(&server);
                let release = {
                    let mut conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(conn) = conns.get_mut(&id) else { break };
                    let was = !conn.shows.is_empty();
                    let had_carry = conn.shows.contains(&Page::Carry);
                    conn.shows = pages.into_iter().collect();
                    // A client can select a host before subscribing. An
                    // intervening open supersedes that unattended request.
                    if !had_carry && conn.shows.contains(&Page::Carry) && conn.opened != server.carry_opened.load(Ordering::Relaxed) {
                        conn.comparison = None;
                    }
                    // (A page shown again is said again, as it stands.)
                    let shows = conn.shows.clone();
                    conn.said.retain(|page, _| shows.contains(page));
                    match (was, conn.shows.is_empty()) {
                        (false, false) => {
                            server.showing.fetch_add(1, Ordering::Relaxed);
                        }
                        (true, true) => {
                            server.showing.fetch_sub(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    if had_carry && !conn.shows.contains(&Page::Carry) { conn.leaving_carry(&server) } else { None }
                };
                if let Some(asked) = release {
                    carry(asked);
                }
                let_go(&server, before, &carry);
                say_pages(&server, &hub);
            }
            Ok(Ask::Do { id: ask, mut what }) => {
                // Some clients select a host and immediately request an
                // action, before the first page arrives. Sample its instance
                // before locking the connection list.
                let opening_instance = match &what {
                    Do::ShowHost { host: Some(key), .. } | Do::ShowAccount { host: Some(key) } | Do::ShowCarry { host: Some(key) } | Do::ShowBackupRestore { host: Some(key) } => {
                        hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(key).map_or(0, |h| h.host_instance_id)
                    }
                    _ => 0,
                };
                let legacy_control = matches!(&what, Do::Host(value) if value.get("action").is_none());
                let (bound, request) = {
                    let mut conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(conn) = conns.get_mut(&id) else { break };
                    let request = matches!(what, Do::ShowCarry { .. }).then_some(CarryRequest::Show { epoch: conn.carry_epoch, instance: opening_instance });
                    (conn.pages.bind(&mut what, opening_instance), request)
                };
                if bound {
                    carry(Asked { conn: id, id: ask, what, legacy_control, carry: request });
                } else if legacy_control {
                    refuse_unbound_control(id, ask);
                } else {
                    let (title, why) = crate::asks::account_changed();
                    tell(id, &Tell::Failed { id: ask, title, why });
                }
            }
            // (Not words of this protocol's: said so, by no id.)
            Err(e) => tell(id, &Tell::Failed { id: 0, title: "not understood".into(), why: Some(e.to_string()) }),
        }
    }
    let before = of_a_host(&server);
    let release = {
        let mut conns = server.conns.lock().unwrap_or_else(|e| e.into_inner());
        conns.remove(&id).and_then(|mut conn| {
            if !conn.shows.is_empty() {
                server.showing.fetch_sub(1, Ordering::Relaxed);
            }
            conn.leaving_carry(&server)
        })
    };
    if let Some(asked) = release {
        carry(asked);
    }
    let_go(&server, before, &carry);
    writer.abort();
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::PermissionsExt as _, time::Duration};

    use olo_rex_manage::{Client, Light};

    use super::*;
    use crate::hub::HostRuntime;

    // Each synthetic move owns its journal and the process-wide Move page.
    // The offline hub's current-thread runtime stays idle throughout.
    fn move_fixture() -> Option<Arc<RexHub>> {
        let dir = crate::test_dir::new("rex-move-");
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            cmd.env_clear().env("HOME", dir.path()).env("XDG_STATE_HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("OLO_POOL_PORT", "0").env("OLO_POOL_PROXY_PORT", "0");
            cmd.env("OLO_DATA", std::env::var_os("OLO_DATA").unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/../../data").into()));
        })
        .is_some()
        {
            return None;
        }
        Some(RexHub::test_offline(|_| {}))
    }

    #[test]
    fn only_clients_comparing_a_host_keep_its_agent_settings_open() {
        use tokio::io::Lines;
        use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

        struct Peer {
            input: Lines<BufReader<OwnedReadHalf>>,
            output: OwnedWriteHalf,
        }

        impl Peer {
            async fn next(&mut self) -> Tell {
                serde_json::from_str(&self.input.next_line().await.unwrap().unwrap()).unwrap()
            }

            async fn send(&mut self, what: Ask) {
                let line = serde_json::to_string(&what).unwrap() + "\n";
                self.output.write_all(line.as_bytes()).await.unwrap();
            }

            async fn open(&mut self, id: u64, host: Option<&str>) -> Tell {
                self.send(Ask::Do { id, what: Do::ShowCarry { host: host.map(str::to_owned) } }).await;
                self.next().await
            }
        }

        let Some(hub) = move_fixture() else { return };
        for key in ["a", "b"] {
            hub.state.lock().unwrap().hosts.insert(key.to_owned(), HostRuntime::test_connected(key, HashMap::new()));
        }
        let server = SERVER.get_or_init(Default::default).clone();
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (release, mut delayed) = mpsc::unbounded_channel();
                let connect = |id| {
                    let (client, socket) = UnixStream::pair().unwrap();
                    let (input, output) = client.into_split();
                    let (app, release) = (hub.clone(), release.clone());
                    let serving = tokio::spawn(serve(
                        server.clone(),
                        hub.clone(),
                        id,
                        socket,
                        Arc::new(move |request| {
                            if request.conn == 0 {
                                assert!(release.send(request).is_ok());
                            } else {
                                request.go(&app);
                            }
                        }),
                    ));
                    (Peer { input: BufReader::new(input).lines(), output }, serving)
                };
                let (mut window, w) = connect(1);
                let (mut agent, a) = connect(2);
                assert!(matches!(window.next().await, Tell::Hello { .. }));
                assert!(matches!(agent.next().await, Tell::Hello { .. }));
                assert_eq!(agent.open(20, Some("a")).await, Tell::Done { id: 20 });
                window.send(Ask::Show(vec![Page::Carry])).await;
                assert!(matches!(window.next().await, Tell::Carry(v) if v["key"] == "a"));
                assert_eq!(window.open(1, Some("b")).await, Tell::Done { id: 1 });
                // An agent with no window cannot replace or close the
                // comparison. The original window can still switch tabs.
                assert!(matches!(agent.open(2, Some("a")).await, Tell::Failed { id: 2, title, why: None } if !title.is_empty()));
                let b = crate::carry::selected("b").unwrap();
                let tab = serde_json::json!({"target":"b","host_instance_id":b,"action":{"tab":1}});
                window.send(Ask::Do { id: 4, what: Do::Carry(tab) }).await;
                assert_eq!(window.next().await, Tell::Done { id: 4 });
                say_pages(&server, &hub);
                assert!(matches!(window.next().await, Tell::Carry(v) if v["key"] == "b" && v["tab"] == 1));

                // Watching alone cannot veto a switch. Explicitly opening
                // that host shares it until this viewer lets go.
                agent.send(Ask::Show(vec![Page::Carry])).await;
                assert!(matches!(agent.next().await, Tell::Carry(v) if v["key"] == "b"));
                assert_eq!(window.open(5, Some("a")).await, Tell::Done { id: 5 });
                // Merely subscribing does not revive the agent's old A.
                assert_eq!(window.open(21, Some("b")).await, Tell::Done { id: 21 });
                assert_eq!(agent.open(3, None).await, Tell::Done { id: 3 });
                assert_eq!(crate::asks::carry_page()["key"], "b");
                assert_eq!(window.open(22, Some("a")).await, Tell::Done { id: 22 });
                assert_eq!(agent.open(6, Some("a")).await, Tell::Done { id: 6 });
                assert!(matches!(agent.open(7, Some("b")).await, Tell::Failed { id: 7, .. }));
                assert!(matches!(window.open(8, Some("b")).await, Tell::Failed { id: 8, .. }));
                assert_eq!(agent.open(9, None).await, Tell::Done { id: 9 });
                assert_eq!(crate::asks::carry_page()["key"], "a");
                assert_eq!(window.open(10, Some("b")).await, Tell::Done { id: 10 });

                // The last viewer disconnects. A passive subscriber must
                // neither keep B alive nor dismiss a later agent request.
                drop(window);
                w.await.unwrap();
                let close = delayed.recv().await.unwrap();
                agent.send(Ask::Show(vec![])).await;
                assert_eq!(agent.open(11, Some("b")).await, Tell::Done { id: 11 });
                close.go(&hub);
                assert_eq!(crate::asks::carry_page()["key"], "b");
                agent.send(Ask::Show(vec![Page::Carry])).await;
                assert!(matches!(agent.next().await, Tell::Carry(v) if v["key"] == "b"));
                agent.send(Ask::Show(vec![])).await;
                delayed.recv().await.unwrap().go(&hub);
                assert!(crate::asks::carry_page().is_null());

                // The same saved key can point to a different runtime.
                // Work selected on the old page cannot reserve the new host.
                agent.send(Ask::Show(vec![Page::Carry])).await;
                assert!(matches!(agent.next().await, Tell::Carry(v) if v.is_null()));
                assert_eq!(agent.open(12, Some("a")).await, Tell::Done { id: 12 });
                let old = crate::carry::selected("a").unwrap();
                let fresh = HostRuntime::test_connected("a", HashMap::new());
                let replacement = fresh.host_instance_id;
                crate::carry::retire("a", old);
                hub.state.lock().unwrap().hosts.insert("a".into(), fresh);
                assert!(!carry_shown("a", replacement));
                assert_eq!(agent.open(13, Some("a")).await, Tell::Done { id: 13 });
                assert!(carry_shown("a", replacement));
                drop(agent);
                a.await.unwrap();
                delayed.recv().await.unwrap().go(&hub);
                assert!(crate::asks::carry_page().is_null());
            })
            .await
            .expect("timed out on the two private Agent Settings connections");
        });
    }

    #[test]
    fn an_older_preferences_cannot_retarget_a_screen_default() {
        type Lines = tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>;

        async fn next(lines: &mut Lines) -> Tell {
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
        }

        async fn rejected(lines: &mut Lines, id: u64) {
            assert!(matches!(next(lines).await, Tell::Failed { id: got, .. } if got == id));
            assert_eq!(next(lines).await, Tell::Host(serde_json::json!({"requires_bound_controls":true})));
        }

        let Some(hub) = move_fixture() else { return };
        let server = SERVER.get_or_init(Default::default).clone();
        let open = || {
            let host = HostRuntime::test_connected("desk", HashMap::new());
            let instance = host.host_instance_id;
            hub.state.lock().unwrap().hosts.insert("desk".into(), host);
            crate::host::open("desk", "Desk", instance);
            instance
        };
        let first = open();
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (client, stream) = UnixStream::pair().unwrap();
                let (tx, mut queued) = mpsc::unbounded_channel();
                let serving = tokio::spawn(serve(
                    server.clone(),
                    hub.clone(),
                    1,
                    stream,
                    Arc::new(move |asked| {
                        let _ = tx.send(asked);
                    }),
                ));
                let (reading, mut write) = client.into_split();
                let mut lines = BufReader::new(reading).lines();
                assert!(matches!(serde_json::from_str::<Tell>(&lines.next_line().await.unwrap().unwrap()).unwrap(), Tell::Hello { .. }));
                write.write_all(b"{\"show\":[\"host\"]}\n").await.unwrap();
                let page: Tell = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert!(matches!(page, Tell::Host(v) if v["shown"]["host_instance_id"] == first));
                // Older Preferences sent Cancel without a job number.
                // It stays pinned to the first installation even after a
                // new one takes its place on this same connection.
                for operation in [41, 42] {
                    say_current(&server, |_| Tell::Host(serde_json::json!({"shown":{"key":"desk","host_instance_id":first,"screen_operation":operation}})));
                    let page: Tell = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert!(matches!(page, Tell::Host(v) if v["shown"]["screen_operation"] == operation));
                    write.write_all(b"{\"do\":{\"id\":8,\"what\":{\"host\":\"screens_cancel\"}}}\n").await.unwrap();
                    let cancel = queued.recv().await.unwrap();
                    let Do::Host(value) = &cancel.what else { panic!("expected Cancel") };
                    let request: HostRequest = serde_json::from_value(value.clone()).unwrap();
                    assert_eq!((request.host_instance_id, request.screen_operation), (first, 41));
                    if operation == 42 {
                        cancel.go(&hub);
                        rejected(&mut lines, 8).await;
                    }
                }

                // A broadcast cannot erase the notice. Choosing the page
                // again restores its other controls without retrying Cancel.
                say_pages(&server, &hub);
                write.write_all(b"{\"do\":{\"id\":6,\"what\":{\"show_host\":{\"host\":\"desk\",\"tab\":\"screens\"}}}}\n").await.unwrap();
                queued.recv().await.unwrap().go(&hub);
                assert_eq!(next(&mut lines).await, Tell::Done { id: 6 });
                say_pages(&server, &hub);
                assert!(matches!(next(&mut lines).await, Tell::Host(v) if v["shown"]["host_instance_id"] == first));

                // The command is already on its way to the app when another
                // machine replaces the host under the same saved key.
                write.write_all(b"{\"do\":{\"id\":7,\"what\":{\"host\":{\"screens_default\":true}}}}\n").await.unwrap();
                let ask = queued.recv().await.unwrap();
                let second = open();
                assert_ne!(first, second);
                ask.go(&hub);
                rejected(&mut lines, 7).await;
                let shown = crate::host::current().unwrap();
                assert!(shown.screens_default.is_none() && shown.screens_default_failed.is_none());

                // The connection still gets the hosts list. A second
                // client can see and use the replacement's actual page.
                write.write_all(b"{\"show\":[\"hosts\",\"host\"]}\n").await.unwrap();
                assert!(matches!(next(&mut lines).await, Tell::Hosts(_)));
                let (peer, second_stream) = UnixStream::pair().unwrap();
                let (send, mut current) = mpsc::unbounded_channel();
                let second_server = tokio::spawn(serve(
                    server.clone(),
                    hub.clone(),
                    2,
                    second_stream,
                    Arc::new(move |asked| {
                        let _ = send.send(asked);
                    }),
                ));
                let (read, mut writer) = peer.into_split();
                let mut observer = BufReader::new(read).lines();
                assert!(matches!(next(&mut observer).await, Tell::Hello { .. }));
                writer.write_all(b"{\"show\":[\"host\"]}\n").await.unwrap();
                assert!(matches!(next(&mut observer).await, Tell::Host(v) if v["shown"]["host_instance_id"] == second));

                // A current client may address the new host. The desktop
                // supplies its screen tools, but its other components are
                // still available for Update All and Remove All.
                use crate::hub::{HostOp, HostThing};
                hub.state.lock().unwrap().hosts.get_mut("desk").unwrap().screens = crate::host_screens::read(Some(0), r#"{"installed":"test","desktop_managed":true}"#);
                for (id, action) in [
                    (9, HostDo::Change(HostThing::Screens, HostOp::Remove)),
                    (10, HostDo::UpdateAll(vec![HostThing::Screens])),
                    (11, HostDo::UpdateAll(vec![HostThing::Skill])),
                    (12, HostDo::RemoveAll(vec![HostThing::Skill])),
                ] {
                    let request = HostRequest { host_key: "desk".into(), host_instance_id: second, screen_operation: 0, action };
                    let line = serde_json::to_string(&Ask::Do { id, what: Do::Host(serde_json::to_value(request).unwrap()) }).unwrap();
                    writer.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                    current.recv().await.unwrap().go(&hub);
                    let reply = next(&mut observer).await;
                    if id <= 10 {
                        assert!(matches!(reply, Tell::Failed { id: got, .. } if got == id));
                    } else {
                        assert_eq!(reply, Tell::Done { id });
                        let expected = if id == 11 { HostOp::Update } else { HostOp::Remove };
                        assert_eq!(crate::host::current().unwrap().failed(HostThing::Skill).map(|(op, _)| op), Some(expected));
                    }
                }
                drop(writer);
                second_server.await.unwrap();
                // A later click that arrived after two distinct host
                // pages must be refused before it reaches the app queue.
                write.write_all(b"{\"show\":[\"host\"]}\n{\"do\":{\"id\":13,\"what\":{\"show_host\":{\"host\":\"desk\",\"tab\":\"screens\"}}}}\n").await.unwrap();
                queued.recv().await.unwrap().go(&hub);
                assert_eq!(next(&mut lines).await, Tell::Done { id: 13 });
                say_current(&server, |page| match page {
                    Page::Host => Tell::Host(serde_json::json!({"shown":{"key":"other","host_instance_id":99}})),
                    _ => page_now(&hub, page),
                });
                assert!(matches!(next(&mut lines).await, Tell::Host(v) if v["shown"]["key"] == "other"));
                write.write_all(b"{\"do\":{\"id\":14,\"what\":{\"host\":{\"screens_default\":true}}}}\n").await.unwrap();
                rejected(&mut lines, 14).await;
                drop(write);
                serving.await.unwrap();
            })
            .await
            .expect("timed out on the private Preferences socket");
        });
    }

    #[test]
    fn an_older_preferences_cannot_retarget_an_agent_settings_or_restore_click() {
        use serde_json::json;

        let Some(hub) = move_fixture() else { return };
        let server = SERVER.get_or_init(Default::default).clone();
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                use tokio::io::{AsyncBufRead, Lines};
                async fn next(lines: &mut Lines<impl AsyncBufRead + Unpin>) -> Tell {
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
                }

                let (client, stream) = UnixStream::pair().unwrap();
                let (tx, mut queued) = mpsc::unbounded_channel();
                // Stop at the UI queue. No action can reach the hub.
                let serving = tokio::spawn(serve(
                    server.clone(),
                    hub.clone(),
                    1,
                    stream,
                    Arc::new(move |asked| {
                        let _ = tx.send(asked.what);
                    }),
                ));
                let (reading, mut write) = client.into_split();
                let mut lines = BufReader::new(reading).lines();
                assert!(matches!(next(&mut lines).await, Tell::Hello { .. }));
                write.write_all(b"{\"show\":[\"carry\",\"backup_restore\"]}\n").await.unwrap();
                for _ in 0..2 {
                    assert!(matches!(next(&mut lines).await, Tell::Carry(v) | Tell::BackupRestore(v) if v.is_null()));
                }
                let show = |host: &str, question: &str| {
                    say_current(&server, |page| match page {
                        Page::Carry => Tell::Carry(json!({"key":host, "tab":0})),
                        Page::BackupRestore => Tell::BackupRestore(json!({
                            "host_key":host, "selected_snapshot":"morning", "dir":"/src",
                            "confirm_replace":{"question":question,"snapshot_id":"morning","snapshot_time":1,
                                "existing":["/dst/one"],"replace_pairs":[["/src/one","/dst/one"]],"keep_both_pairs":[["/src/one","/dst/one copy"]]}
                        })),
                        _ => unreachable!(),
                    })
                };
                show("alpha", "first");
                for _ in 0..2 {
                    assert!(matches!(next(&mut lines).await, Tell::Carry(_) | Tell::BackupRestore(_)));
                }
                write.write_all(b"{\"do\":{\"id\":1,\"what\":{\"carry\":{\"tab\":1}}}}\n").await.unwrap();
                write.write_all(b"{\"do\":{\"id\":2,\"what\":{\"backup_restore\":{\"do\":\"cancel_confirm\"}}}}\n").await.unwrap();
                let Do::Carry(tab) = queued.recv().await.unwrap() else { panic!("missing tab choice") };
                let Do::BackupRestore(cancel) = queued.recv().await.unwrap() else { panic!("missing Cancel") };
                show("alpha", "second");
                assert!(matches!(next(&mut lines).await, Tell::BackupRestore(_)));
                assert_eq!(tab, json!({"target":"alpha","action":{"tab":1}}));
                assert_eq!(cancel, json!({"target":{"host":"alpha","snapshot":"morning","dir":"/src","question":"first"},"action":{"do":"cancel_confirm"}}));

                // Another question arrived while the previous alert was
                // still open. An old reply can now mean either one.
                show("alpha", "third");
                assert!(matches!(next(&mut lines).await, Tell::BackupRestore(_)));
                write.write_all(b"{\"do\":{\"id\":3,\"what\":{\"backup_restore\":{\"do\":\"confirm_restore\",\"keep_both\":false}}}}\n").await.unwrap();
                assert!(matches!(next(&mut lines).await, Tell::Failed { id: 3, .. }));
                show("beta", "fourth");
                for _ in 0..2 {
                    assert!(matches!(next(&mut lines).await, Tell::Carry(_) | Tell::BackupRestore(_)));
                }
                write.write_all(b"{\"do\":{\"id\":4,\"what\":{\"carry\":{\"tab\":1}}}}\n").await.unwrap();
                assert!(matches!(next(&mut lines).await, Tell::Failed { id: 4, .. }));
                write.write_all(b"{\"do\":{\"id\":5,\"what\":{\"backup_restore\":{\"do\":\"stop\"}}}}\n").await.unwrap();
                assert!(matches!(next(&mut lines).await, Tell::Failed { id: 5, .. }));
                assert!(queued.try_recv().is_err());
                write.write_all(b"{\"do\":{\"id\":6,\"what\":{\"carry\":{\"target\":\"beta\",\"action\":{\"tab\":1}}}}}\n").await.unwrap();
                assert_eq!(queued.recv().await.unwrap(), Do::Carry(json!({"target":"beta","action":{"tab":1}})));

                // Replacing the server under this key must not redirect
                // either an older keyed request or an explicit old click.
                for instance in [81, 82] {
                    say_current(&server, |page| match page {
                        Page::Carry => Tell::Carry(json!({"key":"beta", "host_instance_id":instance})),
                        Page::BackupRestore => Tell::BackupRestore(json!({"host_key":"beta", "host_instance_id":instance, "dir":"/src"})),
                        _ => unreachable!(),
                    });
                    assert!(matches!(next(&mut lines).await, Tell::Carry(_) | Tell::BackupRestore(_)));
                    assert!(matches!(next(&mut lines).await, Tell::Carry(_) | Tell::BackupRestore(_)));
                }
                for (id, sent, expected) in [(7, None, 81), (8, Some(81), 81), (9, Some(82), 82)] {
                    let mut action = json!({"target":"beta","action":"apply"});
                    if let Some(instance) = sent {
                        action["host_instance_id"] = instance.into();
                    }
                    let request = json!({"do":{"id":id,"what":{"carry":action}}});
                    write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
                    assert_eq!(queued.recv().await.unwrap(), Do::Carry(json!({"target":"beta","host_instance_id":expected,"action":"apply"})));

                    let mut target = json!({"host":"beta","dir":"/src"});
                    if let Some(instance) = sent {
                        target["host_instance_id"] = instance.into();
                    }
                    let request = json!({"do":{"id":id+10,"what":{"backup_restore":{"target":target,"action":{"do":"stop"}}}}});
                    write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
                    assert_eq!(queued.recv().await.unwrap(), Do::BackupRestore(json!({"target":{"host":"beta","host_instance_id":expected,"dir":"/src"},"action":{"do":"stop"}})));
                }
                drop(write);
                serving.await.unwrap();
            })
            .await
            .expect("timed out on the private Preferences socket");
        });
    }

    #[test]
    fn an_older_preferences_can_clone_only_on_the_account_it_was_shown() {
        use crate::account::{self, Item};

        let Some(hub) = move_fixture() else { return };
        account::tests::busy_accounts(&hub);
        let server = SERVER.get_or_init(Default::default).clone();
        let doer = hub.clone();
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                use tokio::io::{AsyncBufRead, Lines};
                async fn next(lines: &mut Lines<impl AsyncBufRead + Unpin>) -> Tell {
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
                }
                let (client, stream) = UnixStream::pair().unwrap();
                let serving = tokio::spawn(serve(server.clone(), hub.clone(), 1, stream, Arc::new(move |asked| asked.go(&doer))));
                let (reading, mut write) = client.into_split();
                let mut lines = BufReader::new(reading).lines();
                assert!(matches!(next(&mut lines).await, Tell::Hello { .. }));
                // On reconnect an older Preferences subscribes first,
                // then repeats the account key and waits for its page.
                write.write_all(b"{\"show\":[\"account\",\"repos\"]}\n").await.unwrap();
                assert!(matches!(next(&mut lines).await, Tell::Account(v) if v.is_null()));
                assert!(matches!(next(&mut lines).await, Tell::Repos(_)));
                write.write_all(b"{\"do\":{\"id\":1,\"what\":{\"show_account\":{\"host\":\"alpha\"}}}}\n").await.unwrap();
                assert_eq!(next(&mut lines).await, Tell::Done { id: 1 });
                say_pages(&server, &hub);
                assert!(matches!(next(&mut lines).await, Tell::Account(v) if v["shown"]["key"] == "alpha"));
                write.write_all(b"{\"do\":{\"id\":2,\"what\":{\"repos\":\"clone\"}}}\n").await.unwrap();
                assert_eq!(next(&mut lines).await, Tell::Done { id: 2 });
                assert_eq!(account::current().unwrap().queue, [Item::Repos]);
                // The Account window offers the same work through Set Up.
                write.write_all(b"{\"do\":{\"id\":21,\"what\":{\"account\":{\"run\":[\"repos\"]}}}}\n").await.unwrap();
                assert_eq!(next(&mut lines).await, Tell::Done { id: 21 });
                assert_eq!(account::current().unwrap().queue, [Item::Repos]);
                write.write_all(b"{\"do\":{\"id\":22,\"what\":{\"account\":\"check\"}}}\n").await.unwrap();
                assert_eq!(next(&mut lines).await, Tell::Done { id: 22 });
                write.write_all(b"{\"do\":{\"id\":23,\"what\":{\"account\":\"stop\"}}}\n").await.unwrap();
                assert_eq!(next(&mut lines).await, Tell::Done { id: 23 });
                assert!(!account::current().unwrap().busy());
                // A second window changes the shared page before the
                // first window's next Clone reaches the socket.
                assert!(crate::asks::show_account(&hub, Some("beta")));
                say_pages(&server, &hub);
                assert!(matches!(next(&mut lines).await, Tell::Account(v) if v["shown"]["key"] == "beta"));
                write.write_all(b"{\"do\":{\"id\":3,\"what\":{\"repos\":\"clone\"}}}\n").await.unwrap();
                let reply = next(&mut lines).await;
                assert!(account::current().unwrap().queue.is_empty(), "the old Clone reached beta: {reply:?}");
                assert!(matches!(reply, Tell::Failed { id: 3, .. }));
                write.write_all(b"{\"do\":{\"id\":4,\"what\":{\"account\":{\"run\":[\"repos\"]}}}}\n").await.unwrap();
                let reply = next(&mut lines).await;
                assert!(account::current().unwrap().queue.is_empty(), "Set Up for alpha reached beta: {reply:?}");
                assert!(matches!(reply, Tell::Failed { id: 4, .. }));
                write.write_all(b"{\"do\":{\"id\":5,\"what\":{\"account\":{\"run_on\":{\"host\":\"alpha\",\"items\":[\"repos\"]}}}}}\n").await.unwrap();
                assert!(matches!(next(&mut lines).await, Tell::Failed { id: 5, .. }));
                assert!(account::current().unwrap().queue.is_empty());
                write.write_all(b"{\"do\":{\"id\":6,\"what\":{\"account\":{\"run_on\":{\"host\":\"beta\",\"items\":[\"repos\"]}}}}}\n").await.unwrap();
                assert_eq!(next(&mut lines).await, Tell::Done { id: 6 });
                assert_eq!(account::current().unwrap().queue, [Item::Repos]);
                // Beta has work running and queued. Neither action from
                // the old page may follow the window here.
                write.write_all(b"{\"do\":{\"id\":7,\"what\":{\"account\":\"check\"}}}\n").await.unwrap();
                let check = next(&mut lines).await;
                write.write_all(b"{\"do\":{\"id\":8,\"what\":{\"account\":\"stop\"}}}\n").await.unwrap();
                let stop = next(&mut lines).await;
                let beta = account::current().unwrap();
                assert!(beta.doing.is_some() && beta.queue == [Item::Repos], "a stale action interrupted beta: {check:?}, {stop:?}, queue {:?}", beta.queue);
                assert!(matches!(check, Tell::Failed { id: 7, .. }) && matches!(stop, Tell::Failed { id: 8, .. }));
                for action in ["check", "stop", "remove_skill"] {
                    let line = serde_json::json!({"do":{"id":9,"what":{"account":{"on_host":{"host":"alpha","action":action}}}}});
                    write.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                    assert!(matches!(next(&mut lines).await, Tell::Failed { id: 9, .. }));
                }
                assert_eq!(account::current().unwrap().queue, [Item::Repos]);
                write.write_all(b"{\"do\":{\"id\":10,\"what\":{\"account\":{\"on_host\":{\"host\":\"beta\",\"action\":\"stop\"}}}}}\n").await.unwrap();
                assert_eq!(next(&mut lines).await, Tell::Done { id: 10 });
                assert!(!account::current().unwrap().busy());
                // Reopen a different machine under exactly the same key.
                // Old requests with a key alone stay bound to the first
                // instance seen on this connection.
                let old = account::current().unwrap().host_instance_id;
                account::retire("beta", old);
                let new_host = HostRuntime::test_connected("beta", HashMap::new());
                let fresh = new_host.host_instance_id;
                hub.state.lock().unwrap().hosts.insert("beta".into(), new_host);
                assert!(crate::asks::show_account(&hub, Some("beta")));
                let worker = account::tests::hold_step(&hub);
                // A read that saw the account between removal and reopen
                // finishes after the replacement was sent. It must not
                // leave an old null page ahead of the next action reply.
                say_current(&server, |page| match page {
                    Page::Account => {
                        say_pages(&server, &hub);
                        Tell::Account(serde_json::Value::Null)
                    }
                    _ => page_now(&hub, page),
                });
                assert!(matches!(next(&mut lines).await, Tell::Account(v) if v["shown"]["host_instance_id"] == fresh));
                for (id, what) in [
                    (11, serde_json::json!({"repos":{"clone_on":{"host":"beta"}}})),
                    (12, serde_json::json!({"account":{"on_host":{"host":"beta","action":"stop"}}})),
                    (13, serde_json::json!({"account":{"on_host":{"host":"beta","host_instance_id":old,"action":"stop"}}})),
                    (14, serde_json::json!({"account":{"run_on":{"host":"beta","host_instance_id":old,"items":["repos"]}}})),
                    (15, serde_json::json!({"repos":{"clone_on":{"host":"beta","host_instance_id":fresh}}})),
                    (16, serde_json::json!({"account":{"on_host":{"host":"beta","host_instance_id":fresh,"action":"stop"}}})),
                ] {
                    let line = serde_json::json!({"do":{"id":id,"what":what}});
                    write.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                    let reply = next(&mut lines).await;
                    let shown = account::current().unwrap();
                    if id < 15 {
                        assert!(matches!(reply, Tell::Failed { id: got, .. } if got == id));
                        assert!(shown.doing.is_some() && shown.queue.is_empty());
                    } else {
                        assert_eq!(reply, Tell::Done { id });
                        if id == 15 {
                            assert_eq!(shown.queue, [Item::Repos]);
                        } else {
                            assert!(!shown.busy());
                        }
                    }
                }
                assert!(worker.await.unwrap_err().is_cancelled());
                drop(write);
                serving.await.unwrap();
            })
            .await
            .expect("timed out waiting for Rex on the private socket");
        });
    }

    #[test]
    fn closing_the_move_window_leaves_copy_switch_and_undo_running() {
        use olo_rex_panels::move_panel::MoveDo;
        let Some(hub) = move_fixture() else { return };
        let dispatch = |what| Asked { conn: 0, id: 0, legacy_control: false, what, carry: None }.go(&hub);
        assert!(crate::moving::show_demo("copying"));
        dispatch(Do::Move(serde_json::to_value(MoveDo::Cancel).unwrap()));
        assert!(crate::asks::move_page().is_null(), "explicit Cancel must stop the first copy");
        for stage in ["choosing", "confirm", "copying", "switching", "going-back"] {
            assert!(crate::moving::show_demo(stage));
            let before = crate::asks::move_page();
            dispatch(held(Page::Move).unwrap());
            if matches!(stage, "choosing" | "confirm") {
                assert!(crate::asks::move_page().is_null(), "{stage}");
            } else {
                assert_eq!(crate::asks::move_page(), before, "{stage}");
            }
        }
    }

    #[test]
    fn a_late_move_button_cannot_replace_the_work_in_progress() {
        use olo_rex_panels::move_panel::MoveDo;
        let Some(hub) = move_fixture() else { return };
        for (stage, button) in [("choosing", MoveDo::AddHost), ("copying", MoveDo::Go), ("switching", MoveDo::GoBack), ("going-back", MoveDo::Close), ("switching", MoveDo::Cancel)] {
            assert!(crate::moving::show_demo(stage));
            let before = crate::asks::move_page();
            let what = Do::Move(serde_json::to_value(button).unwrap());
            Asked { conn: 0, id: 0, legacy_control: false, what, carry: None }.go(&hub);
            assert_eq!(crate::asks::move_page(), before, "{stage}");
        }
    }

    fn move_button(hub: &Arc<RexHub>, button: olo_rex_panels::move_panel::MoveDo) {
        Asked { conn: 0, id: 0, legacy_control: false, carry: None, what: Do::Move(serde_json::to_value(button).unwrap()) }.go(hub);
    }

    fn recover_move(hub: &Arc<RexHub>, done: &[&str]) {
        use crate::moving::{Journal, Stage};
        assert!(crate::moving::show_demo("confirm"));
        let mv = crate::moving::current().unwrap();
        let Stage::Confirm { plan, .. } = mv.stage else { unreachable!() };
        crate::moving::cancel(hub);
        let j = Journal {
            id: "prior".into(),
            source: mv.source,
            source_label: mv.source_label,
            dest: mv.dest.unwrap(),
            dest_label: mv.dest_label,
            plan: *plan,
            done: done.iter().map(|s| s.to_string()).collect(),
            ..Journal::default()
        };
        let mut old = serde_json::to_value(j).unwrap();
        old.as_object_mut().unwrap().remove("pool_moved");
        let dir = olo_xdg::state_dir().join("rex/moves");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("prior.json"), serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(crate::moving::resume_unfinished(false));
    }

    /// Rex quits and starts again. The recovery file remains on disk, and
    /// the move can be taken up once the work under way has ended.
    fn start_again(hub: &Arc<RexHub>) {
        crate::moving::quits();
        let taken_up = hub.rt.block_on(async {
            for _ in 0..100 {
                if crate::moving::resume_unfinished(false) {
                    return true;
                }
                tokio::task::yield_now().await;
            }
            false
        });
        assert!(taken_up, "the work that was under way never let go of the move");
    }

    #[test]
    fn screen_setup_translates_host_status_and_preserves_the_reported_names() {
        use crate::host_screens::{self, Heard, Installing};

        let Some(_hub) = move_fixture() else { return };
        olo_kit::words::set("de");
        assert_eq!(olo_kit::words::tr("Check Again"), "Erneut prüfen");
        let status = r#"{"installed":"2026.11.26","missing":["libEGL.so.1","Open"],"running":["Open","画面"]}"#;
        let host = host_screens::read(Some(3), status).unwrap();
        assert_eq!(host.lacking().as_deref(), Some("Auf dem Host fehlen Bibliotheken (libEGL.so.1, Open). Installieren Sie sie als root und klicken Sie auf „Erneut prüfen“."));
        assert_eq!(host.running_said().as_deref(), Some("2 Bildschirme laufen (Open, 画面)."));
        let mut install = Installing::default();
        assert!(matches!(install.hear(r#"{"doing":"chrome"}"#), Heard::Progress(_, _)));
        assert!(matches!(install.hear(r#"{"doing":"downloading"}"#), Heard::Progress(label, _) if label == "Chrome wird heruntergeladen"));
        assert_eq!(install.hear(r#"{"error":"Open"}"#), Heard::Error("Open".into()));
    }

    #[test]
    fn ports_explain_a_saved_forward_without_translating_the_command_or_errors() {
        let Some(hub) = move_fixture() else { return };
        {
            let mut state = hub.state.lock().unwrap();
            state.kept_forwards.push(olo_protocol::RexKeptForward {
                host: "Open".into(),
                remote_host: "example.invalid".into(),
                remote_port: 8000,
                local_port: 48000,
                made: olo_protocol::RexForwardMaker::Agent,
            });
            state.settings.host_policies.insert("Open".into(), crate::settings::HostBridgePolicy { allow_localhost_autoforward: true, ..Default::default() });
        }
        for (language, expected) in [
            ("en", "The olo forward command set this up. Rex restores it after a restart. Stop removes it."),
            ("de", "Der Befehl olo forward hat diese Weiterleitung eingerichtet. Rex stellt sie beim Neustart wieder her. „Stoppen“ entfernt sie."),
        ] {
            olo_kit::words::set(language);
            let row = ports(&hub).rows.into_iter().find(|r| r.host == "Open").unwrap();
            assert!(row.trouble.is_none());
            assert!(row.kept);
            assert_eq!(row.line, expected);
        }
        hub.state.lock().unwrap().kept_forward_errors.insert(("Open".into(), "example.invalid".into(), 8000, 48000), "Open".into());
        let failed = ports(&hub).rows.into_iter().find(|r| r.host == "Open").unwrap();
        assert_eq!(failed.trouble.as_deref(), Some("Open"));
    }

    #[test]
    fn host_indicators_name_the_window_each_one_opens_in_the_desktop_language() {
        use olo_rex_client::{RexEndpoint, SshSessionPool};
        use olo_rex_panels::records::HostHelper;

        let Some(hub) = move_fixture() else { return };
        let mut state = hub.state.lock().unwrap();
        let mut host = HostRuntime::test_connected("sample", HashMap::new());
        host.is_local = false;
        host.label = "Open".into();
        host.endpoint = Some(RexEndpoint::parse("ssh://you@example.invalid", Arc::new(SshSessionPool::default()), None).unwrap());
        host.helper = HostHelper::Used;
        host.helper_current = Some(false);
        host.skill_there = Some(true);
        host.skill_current = Some(false);
        state.hosts.insert("sample".into(), host);
        olo_kit::words::set("de");
        let marks = state.host_has("sample").unwrap();
        assert!(marks.helper.on);
        assert_eq!(marks.helper.said, "Für die Tipphilfe auf „Open“ ist ein Update verfügbar. Hier klicken, um „Olo-Integration“ zu öffnen.");
        assert_eq!(marks.skill.unwrap().said, "Für Olos Skill für Agenten auf „Open“ ist ein Update verfügbar. Hier klicken, um die Kontoeinstellungen zu öffnen.");
    }

    #[test]
    fn preferences_receives_the_translated_move_failure_and_original_host_message() {
        use crate::moving::{self, Stage};
        let Some(hub) = move_fixture() else { return };
        olo_kit::words::set("de");
        assert_eq!(olo_kit::words::tr("Move Account"), "Konto verschieben");
        let failure = || {
            let page: moving::Move = serde_json::from_value(crate::asks::move_page()).unwrap();
            let Stage::Failed { what, why, stopped, .. } = page.stage else { panic!("expected a move failure") };
            (what, why, stopped)
        };
        recover_move(&hub, &["rsync"]);
        let (title, why, stopped) = failure();
        assert_eq!(title, "Rex wurde vor Abschluss des Umzugs geschlossen");
        assert!(why.contains("build") && !stopped);
        recover_move(&hub, &["rsync", "allowed", "kept", "pass1", "stopped"]);
        let (title, why, stopped) = failure();
        assert_eq!(title, "Rex wurde während des Umzugs geschlossen");
        assert!(why.contains("build") && stopped);
        assert!(moving::show_demo("failed"));
        let (title, why, stopped) = failure();
        assert_eq!(title, "Der Kopiervorgang wurde nicht abgeschlossen");
        assert_eq!(why, "the copy ended early (unexpected end of file)");
        assert!(!stopped);
    }

    #[test]
    fn a_saved_preview_still_needs_confirmation_but_an_existing_copy_resumes() {
        use crate::moving::{self, Stage};
        use olo_rex_panels::move_panel::MoveDo;
        let Some(hub) = move_fixture() else { return };
        recover_move(&hub, &[]);
        assert!(matches!(moving::current().unwrap().stage, Stage::Confirm { .. }));
        moving::cancel(&hub);
        recover_move(&hub, &["rsync"]);
        assert!(matches!(moving::current().unwrap().stage, Stage::Failed { stopped: false, .. }));
        move_button(&hub, MoveDo::Go);
        assert!(matches!(moving::current().unwrap().stage, Stage::Copying { .. }));
    }

    #[test]
    fn move_checks_the_selected_space_and_retries_an_incomplete_inspection() {
        use crate::moving::{self, Stage};
        use olo_rex_panels::move_panel::MoveDo;
        let Some(hub) = move_fixture() else { return };
        assert!(moving::show_demo("failed"));
        move_button(&hub, MoveDo::Go);
        assert!(matches!(moving::current().unwrap().stage, Stage::Looking { .. }));
        assert!(moving::show_demo("confirm-tight"));
        move_button(&hub, MoveDo::Go);
        assert!(matches!(moving::current().unwrap().stage, Stage::Confirm { .. }));
        move_button(&hub, MoveDo::VarTmp(false));
        move_button(&hub, MoveDo::Go);
        assert!(matches!(moving::current().unwrap().stage, Stage::Copying { .. }));
    }

    #[test]
    fn an_interrupted_undo_cannot_restart_the_forward_move() {
        use crate::moving::{self, Stage};
        use olo_rex_panels::move_panel::MoveDo;
        let Some(hub) = move_fixture() else { return };
        recover_move(&hub, &["rsync", "allowed", "kept", "pass1", "stopped"]);
        assert!(moving::held("build").is_some());
        move_button(&hub, MoveDo::GoBack);
        assert!(matches!(moving::current().unwrap().stage, Stage::GoingBack));
        start_again(&hub);
        move_button(&hub, MoveDo::Go);
        assert!(matches!(moving::current().unwrap().stage, Stage::GoingBack));
    }

    #[test]
    fn a_canceled_first_copy_retries_its_undo_after_a_restart() {
        use crate::moving::{self, Stage};
        use olo_rex_panels::move_panel::MoveDo;
        let Some(hub) = move_fixture() else { return };
        recover_move(&hub, &["rsync", "allowed", "kept"]);
        move_button(&hub, MoveDo::Go);
        assert!(matches!(moving::current().unwrap().stage, Stage::Copying { .. }));
        // The Copying button after the double-click guard has elapsed.
        moving::cancel_if(&hub, |stage| matches!(stage, Stage::Copying { .. }));
        assert!(matches!(moving::current().map(|mv| mv.stage), Some(Stage::GoingBack)));
        assert!(moving::held("build").is_none());
        // Losing the window and then restarting Rex must not restart the copy.
        Asked { conn: 0, id: 0, legacy_control: false, carry: None, what: held(Page::Move).unwrap() }.go(&hub);
        start_again(&hub);
        assert!(matches!(moving::current().unwrap().stage, Stage::Failed { stopped: false, undoing: true, .. }));
        move_button(&hub, MoveDo::Go);
        assert!(matches!(moving::current().unwrap().stage, Stage::GoingBack));
    }

    /// A pane's whole talk with the app, over a socket of the test's own
    /// and a hub with one far host: the page it shows is said as it
    /// stands; what it asks of no host is refused, by the ask's id, and
    /// nothing is said again of a page that stands as it did; what it
    /// asks of the host is done there, answered, and the page said again
    /// as it then stands. (Preferences draws from exactly these words:
    /// a page not pushed is a Connect button that seems to do nothing; a
    /// page said again at every nudge is work at rest.)
    ///
    /// And a host's own page (protocol 2), which Preferences draws beside
    /// its list: asked for by the host's key, it is said whole, in the
    /// records the page is drawn from; a button's own word is done here
    /// and the page said again as it then reads (else a tab clicked in
    /// the pane never changes); and when the pane shows it no more the
    /// app lets go of the host (else root's connection to it is kept for
    /// a page nobody looks at).
    #[test]
    fn a_pane_is_told_how_the_hosts_stand_and_what_it_asks_is_done() {
        let _account = crate::account::tests::turn();
        let scratch = crate::test_dir::with_limit("rx-", 107 - "/manage.sock.4294967295".len());
        let dir = scratch.path().to_owned();
        let sock = dir.join("manage.sock");
        let hub = RexHub::test_offline(|_| {});
        {
            let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut host = HostRuntime::test_connected("far", HashMap::new());
            (host.label, host.is_local, host.endpoint_raw) = ("Build".into(), false, "ssh://you@127.0.0.1:1".into());
            st.hosts.insert("far".into(), host);
            st.host_order.push("far".into());
        }
        let doer = hub.clone();
        assert!(listen(&hub, &sock, false, Arc::new(move |asked: Asked| asked.go(&doer))));
        // (The hub's runtime is the test's own thread: it runs while the
        // test waits.)
        let wait = |what: &str, ready: &mut dyn FnMut() -> bool| {
            hub.rt.block_on(async {
                let waited = tokio::time::timeout(Duration::from_secs(10), async {
                    while !ready() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                waited.await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
            });
        };
        wait("the socket", &mut || sock.exists());
        assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600, "the account's alone");

        let (tx, rx) = std::sync::mpsc::channel::<Tell>();
        let client = Client::connect_at(&sock, move |tell| drop(tx.send(tell)), || {}).expect("the socket answers");
        let next = |what: &str| -> Tell {
            let mut word = None;
            wait(what, &mut || {
                word = rx.try_recv().ok();
                word.is_some()
            });
            word.expect("a word")
        };
        assert!(matches!(next("hello"), Tell::Hello { protocol: olo_rex_manage::PROTOCOL, .. }));

        assert!(client.say(&Ask::Show(vec![Page::Hosts])));
        let Tell::Hosts(hosts) = next("the hosts, as they stand") else { panic!("not the hosts") };
        let far = hosts.rows.iter().find(|h| h.key == "far").expect("the far host has a row");
        assert_eq!((far.name.as_str(), far.light, far.state.as_str(), far.connects, far.disconnects, far.far), ("Build", Light::On, "Connected", false, true, true), "{far:?}");

        // Asked of a host that isn't one: refused by the ask's id. (The
        // page stands as it did, and is not said again: the next word is
        // the next ask's answer.)
        assert!(client.say(&Ask::Do { id: 1, what: Do::Disconnect { host: "nobody".into() } }));
        let refused = next("the refusal");
        assert!(matches!(&refused, Tell::Failed { id: 1, title, .. } if title.contains("nobody")), "{refused:?}");

        // The host's own page. (The app keeps one host's at a time, as
        // its window was of one: the other tests that set it wait.)
        {
            use olo_rex_panels::{host_panel::HostDo, records::HostPage};
            let _one_host = crate::host::TEST_LIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            crate::host::close();
            assert!(client.say(&Ask::Show(vec![Page::Hosts, Page::Host])));
            assert_eq!(next("the page of no host"), Tell::Host(serde_json::Value::Null));
            // (Its answer and the page come in either order: the page is
            // what is waited for.)
            let page = |what: &str| -> HostPage {
                loop {
                    match next(what) {
                        Tell::Host(said) if !said.is_null() => break serde_json::from_value(said).expect("the page reads as the records Preferences draws from"),
                        Tell::Done { .. } => {}
                        other => panic!("{what}: {other:?}"),
                    }
                }
            };
            assert!(client.say(&Ask::Do { id: 3, what: Do::ShowHost { host: Some("far".into()), tab: Some("files".into()) } }));
            let said = page("the far host's page");
            assert_eq!((said.shown.key.as_str(), said.shown.tab, said.stands.name.as_str(), said.stands.conn.clone()), ("far", 2, "Build", HostConnState::Connected), "{said:?}");
            assert!(client.say(&Ask::Do { id: 4, what: Do::Host(serde_json::to_value(HostDo::Tab(1)).unwrap()) }));
            // (A page said for another reason before the ask was taken up
            // still has the tab before: the one waited for is the page at
            // the tab asked for, which `next` gives ten seconds to come.)
            while page("the page, at the tab its button chose").shown.tab != 1 {}
            // (A host that isn't one: refused, and the page stays the far
            // host's.)
            assert!(client.say(&Ask::Do { id: 5, what: Do::ShowHost { host: Some("nobody".into()), tab: None } }));
            // (The far host's page may be said again meanwhile, whenever
            // it reads otherwise: what the host answers of its pool comes
            // when it comes, here a port that refuses. On a busy
            // computer it came here, and before the answer below, and the
            // test read it as the answer: 2026-12-02, a release's suite.)
            let refused = loop {
                match next("the refusal of a page of no host") {
                    Tell::Done { .. } | Tell::Host(_) => {}
                    other => break other,
                }
            };
            assert!(matches!(&refused, Tell::Failed { id: 5, .. }), "{refused:?}");
            assert_eq!(crate::host::current().map(|shown| shown.key), Some("far".to_owned()));
            // The pane shows another section: the host is let go of.
            assert!(client.say(&Ask::Show(vec![Page::Hosts])));
            wait("the host let go of", &mut || crate::host::current().is_none());
        }

        // The five windows of a host moved to Preferences (protocol 3):
        // account, agent settings, repositories, add host / setup, and
        // move. Each is said as the records `olo-rex-panels` draws from,
        // refuses invalid asks by id, applies its actions, and lets go
        // of what it held when no connection shows its page any longer.
        {
            use olo_rex_client::{ServerMode, repos::Repo};
            use olo_rex_panels::{
                account, carry,
                carry::CarryAsk,
                moving,
                repos_panel::{self, ReposAsk},
                setup,
                setup_panel::SetupAsk,
            };

            // Repositories: invalid entry rejected whole; valid list kept and pushed.
            assert!(client.say(&Ask::Show(vec![Page::Hosts, Page::Repos])));
            let repos_page = |what: &str| -> repos_panel::Page {
                loop {
                    match next(what) {
                        Tell::Repos(said) if !said.is_null() => break serde_json::from_value(said).expect("repos page reads as records"),
                        Tell::Done { .. } | Tell::Host(_) => {}
                        other => panic!("{what}: {other:?}"),
                    }
                }
            };
            assert!(repos_page("initial empty repos").repos.is_empty());
            assert!(client.say(&Ask::Do { id: 10, what: Do::Repos(serde_json::to_value(ReposAsk::Set(vec![Repo { url: String::new(), folder: String::new(), setup: String::new() }])).unwrap()) }));
            let refused = loop {
                match next("refusal of empty repo url") {
                    Tell::Done { .. } | Tell::Host(_) | Tell::Repos(_) => {}
                    other => break other,
                }
            };
            assert!(matches!(&refused, Tell::Failed { id: 10, title, .. } if title.contains("repositories")), "{refused:?}");
            let repo = Repo { url: "git@github.com:example/olo.git".into(), folder: "~/src/olo".into(), setup: String::new() };
            assert!(client.say(&Ask::Do { id: 11, what: Do::Repos(serde_json::to_value(ReposAsk::Set(vec![repo.clone()])).unwrap()) }));
            assert_eq!(repos_page("kept repository pushed").repos, vec![repo]);

            // Account: null until shown for a far host; unknown host refused; let go when unshown.
            crate::account::close();
            assert!(client.say(&Ask::Show(vec![Page::Hosts, Page::Account])));
            let wait_account_null = loop {
                match next("account null") {
                    Tell::Account(v) if v.is_null() => break true,
                    Tell::Done { .. } | Tell::Host(_) | Tell::Repos(_) => {}
                    other => panic!("account null: {other:?}"),
                }
            };
            assert!(wait_account_null);
            assert!(client.say(&Ask::Do { id: 12, what: Do::ShowAccount { host: Some("nobody".into()) } }));
            let refused = loop {
                match next("refusal of unknown account host") {
                    Tell::Done { .. } | Tell::Host(_) | Tell::Repos(_) | Tell::Account(_) => {}
                    other => break other,
                }
            };
            assert!(matches!(&refused, Tell::Failed { id: 12, .. }), "{refused:?}");
            assert!(client.say(&Ask::Do { id: 13, what: Do::ShowAccount { host: Some("far".into()) } }));
            let acct: account::Page = loop {
                match next("far host account page") {
                    Tell::Account(v) if !v.is_null() => break serde_json::from_value(v).expect("account page reads as records"),
                    Tell::Done { .. } | Tell::Host(_) | Tell::Repos(_) => {}
                    other => panic!("account page: {other:?}"),
                }
            };
            assert_eq!((acct.shown.key.as_str(), acct.stands.name.as_str()), ("far", "Build"));
            assert!(client.say(&Ask::Show(vec![Page::Hosts])));
            wait("account let go of", &mut || crate::account::current().is_none());

            // Agent Settings (carry): opened, tab switched over the socket, let go when unshown.
            crate::carry::close();
            assert!(client.say(&Ask::Show(vec![Page::Hosts, Page::Carry])));
            loop {
                match next("carry null") {
                    Tell::Carry(v) if v.is_null() => break,
                    Tell::Done { .. } | Tell::Host(_) | Tell::Account(_) => {}
                    other => panic!("carry null: {other:?}"),
                }
            }
            assert!(client.say(&Ask::Do { id: 14, what: Do::ShowCarry { host: Some("far".into()) } }));
            let shown: carry::Shown = loop {
                match next("far host carry page") {
                    Tell::Carry(v) if !v.is_null() => break serde_json::from_value(v).expect("carry page reads as records"),
                    Tell::Done { .. } | Tell::Account(_) => {}
                    other => panic!("carry page: {other:?}"),
                }
            };
            assert_eq!((shown.key.as_str(), shown.tab), ("far", 0));
            // Account Copy must leave a subscribed comparison intact.
            assert!(crate::asks::show_account(&hub, Some("far")));
            let copy = crate::account::Item::Carry;
            assert!(crate::account::run_on(&hub, &[copy], "far", shown.host_instance_id));
            let account = crate::account::current().unwrap();
            assert_eq!(account.failed(copy), Some(olo_kit::words::tr("Close the agent settings comparison, then try again.")));
            crate::account::close();
            assert!(client.say(&Ask::Do { id: 15, what: Do::Carry(serde_json::to_value(CarryAsk::Tab(1)).unwrap()) }));
            loop {
                match next("carry page at tab 1") {
                    Tell::Carry(v) if !v.is_null() => {
                        let c: carry::Shown = serde_json::from_value(v).expect("carry page");
                        if c.tab == 1 {
                            break;
                        }
                    }
                    Tell::Done { .. } | Tell::Account(_) => {}
                    other => panic!("carry tab 1: {other:?}"),
                }
            }
            assert!(client.say(&Ask::Show(vec![Page::Hosts])));
            wait("carry let go of", &mut || crate::carry::current().is_none());

            // Setup (Add Host): empty address refused; valid SSH host starts Looking; let go cancels it.
            crate::setup::back();
            assert!(client.say(&Ask::Show(vec![Page::Hosts, Page::Setup])));
            loop {
                match next("setup null") {
                    Tell::Setup(v) if v.is_null() => break,
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) => {}
                    other => panic!("setup null: {other:?}"),
                }
            }
            assert!(
                client.say(&Ask::Do {
                    id: 16,
                    what: Do::Setup(serde_json::to_value(SetupAsk::Begin { name: String::new(), address: String::new(), mode: ServerMode::default(), set_up: true }).unwrap()),
                })
            );
            let refused = loop {
                match next("refusal of empty host address") {
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) | Tell::Setup(_) => {}
                    other => break other,
                }
            };
            assert!(matches!(&refused, Tell::Failed { id: 16, title, .. } if title.contains("add the host")), "{refused:?}");
            assert!(client.say(&Ask::Do {
                id: 17,
                what: Do::Setup(serde_json::to_value(SetupAsk::Begin { name: "lab".into(), address: "ssh://you@127.0.0.2:1".into(), mode: ServerMode::default(), set_up: true }).unwrap()),
            }));
            let st: setup::Setup = loop {
                match next("setup looking page") {
                    Tell::Setup(v) if !v.is_null() => break serde_json::from_value(v).expect("setup page reads as records"),
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) => {}
                    other => panic!("setup page: {other:?}"),
                }
            };
            assert_eq!(st.name, "lab");
            assert!(client.say(&Ask::Show(vec![Page::Hosts])));
            wait("setup let go of", &mut || crate::setup::current().is_none());

            // Move Account: unknown host refused; far SSH host opens Choosing; let go cancels it.
            crate::moving::cancel(&hub);
            assert!(client.say(&Ask::Show(vec![Page::Hosts, Page::Move])));
            loop {
                match next("move null") {
                    Tell::Move(v) if v.is_null() => break,
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) | Tell::Setup(_) => {}
                    other => panic!("move null: {other:?}"),
                }
            }
            assert!(client.say(&Ask::Do { id: 18, what: Do::ShowMove { host: Some("nobody".into()) } }));
            let refused = loop {
                match next("refusal of unknown move host") {
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) | Tell::Setup(_) | Tell::Move(_) => {}
                    other => break other,
                }
            };
            assert!(matches!(&refused, Tell::Failed { id: 18, title, .. } if title.contains("move")), "{refused:?}");
            assert!(client.say(&Ask::Do { id: 19, what: Do::ShowMove { host: Some("far".into()) } }));
            let mv: moving::Move = loop {
                match next("move choosing page") {
                    Tell::Move(v) if !v.is_null() => break serde_json::from_value(v).expect("move page reads as records"),
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) | Tell::Setup(_) => {}
                    other => panic!("move page: {other:?}"),
                }
            };
            assert_eq!(mv.source, "far");
            assert!(client.say(&Ask::Show(vec![Page::Hosts])));
            wait("move let go of", &mut || crate::moving::current().is_none());

            // Backup Restore (protocol 4): null until opened, unknown host refused, opens for far host, lets go when unshown.
            crate::backup::show_restore(&hub, None);
            assert!(client.say(&Ask::Show(vec![Page::Hosts, Page::BackupRestore])));
            loop {
                match next("backup restore null") {
                    Tell::BackupRestore(v) if v.is_null() => break,
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) | Tell::Setup(_) | Tell::Move(_) => {}
                    other => panic!("backup restore null: {other:?}"),
                }
            }
            assert!(client.say(&Ask::Do { id: 20, what: Do::ShowBackupRestore { host: Some("nobody".into()) } }));
            let refused = loop {
                match next("refusal of unknown backup restore host") {
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) | Tell::Setup(_) | Tell::Move(_) | Tell::BackupRestore(_) => {}
                    other => break other,
                }
            };
            assert!(matches!(&refused, Tell::Failed { id: 20, .. }), "{refused:?}");
            assert!(client.say(&Ask::Do { id: 21, what: Do::ShowBackupRestore { host: Some("far".into()) } }));
            let br: olo_rex_panels::records::HostBackupRestorePage = loop {
                match next("backup restore page") {
                    Tell::BackupRestore(v) if !v.is_null() => break serde_json::from_value(v).expect("backup restore page reads as records"),
                    Tell::Done { .. } | Tell::Account(_) | Tell::Carry(_) | Tell::Setup(_) | Tell::Move(_) => {}
                    other => panic!("backup restore page: {other:?}"),
                }
            };
            assert_eq!((br.host_key.as_str(), br.host_name.as_str()), ("far", "Build"));
            assert!(client.say(&Ask::Show(vec![Page::Hosts])));
            wait("backup restore let go of", &mut || crate::backup::restore_page().is_none());
        }

        // Asked of the host: done there, answered, and the page said as
        // it stands now.
        assert!(client.say(&Ask::Do { id: 2, what: Do::Disconnect { host: "far".into() } }));
        // (Pages said before the pane ceased to show them may still be
        // on their way: not this ask's answer.)
        let answer = loop {
            match next("the answer") {
                Tell::Host(_) | Tell::Account(_) | Tell::Carry(_) | Tell::Repos(_) | Tell::Setup(_) | Tell::Move(_) | Tell::BackupRestore(_) => {}
                Tell::Done { id, .. } if id != 2 => {}
                other => break other,
            }
        };
        assert_eq!(answer, Tell::Done { id: 2 });
        let Tell::Hosts(hosts) = next("the hosts, the far one let go of") else { panic!("not the hosts") };
        let far = hosts.rows.iter().find(|h| h.key == "far").expect("the far host keeps its row");
        assert_eq!((far.light, far.state.as_str(), far.connects, far.disconnects), (Light::Off, "Disconnected", true, false), "{far:?}");
        assert_eq!(hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts["far"].conn_state, HostConnState::Disconnected);

        drop(client);
    }
}
