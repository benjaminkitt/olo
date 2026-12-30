//! The freedesktop notification service (org.freedesktop.Notifications,
//! spec 1.2) on the session bus: calls come in on zbus's thread and go
//! to the UI as [`In`]; the UI answers with [`Bus::closed`],
//! [`Bus::action`] (after [`Bus::activation_token`]) and [`Bus::replied`].

use std::{
    collections::HashMap,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use olo_protocol::{
    CardSize, NoteLook, NoteStyle,
    notifications::{FileId, hint},
};
use zbus::zvariant::OwnedValue;

use crate::markup::{self, Span};

pub const NAME: &str = "org.freedesktop.Notifications";
pub const PATH: &str = "/org/freedesktop/Notifications";
/// Ours, beside the standard one: the history and Do Not Disturb, for the
/// command line, Deskbar and agents (and what apps say has been seen).
pub use olo_protocol::notifications::{CONTROL, CONTROL_PATH};

/// How long a notification stays when its sender leaves it to us.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(6);

/// A picture sent with a notification (the `image-data` hint): RGBA.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// What kind of news it is, as Haiku's BNotification has it: each looks
/// a little different. What it *is*, not how it arrives: how pressing it
/// is, is `Note::urgent` (a call is urgent and no error; a backup that
/// failed overnight is an error and not urgent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Information,
    /// Wants attention (a message for you, a call).
    Important,
    /// Something went wrong (its sender says so: `x-olo-type` error, or
    /// a category of the spec's that ends in ".error"): a stop sign, and
    /// it stays until dismissed.
    Error,
    /// A job under way, with a bar (the `value` hint).
    Progress,
}

/// What to play when it comes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sound {
    /// The desktop's notification sound.
    Default,
    /// A freedesktop sound theme name (`message-new-instant`).
    Name(String),
    /// A named sound at a percentage of its recorded volume.
    NamedAt(String, u8),
    File(std::path::PathBuf),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub id: u32,
    /// Who sent it: its connection's unique name on the bus (":1.42").
    /// Its actions reach the app only while that connection is there: an
    /// app that quit, or started again (an upgrade re-executes Olo's
    /// apps), knows nothing of it ([`In::SenderGone`]).
    pub sender: Option<String>,
    /// The generation of its sender's claim on its number (`Owners`): its
    /// close is told only while that's still the note its sender has (0:
    /// nobody's, a GTK app's, one brought back from the list).
    pub generation: u64,
    /// It replaces the one with this id (shown in its place).
    pub replaces: bool,
    pub app_name: String,
    /// The sending app's desktop entry (`org.gnome.Calendar`), when it says.
    pub desktop_entry: Option<String>,
    /// A saved capture's preferred display. This belongs only to the live banner.
    pub output: Option<String>,
    /// An icon name or path (ours, the theme's, or a file).
    pub icon: Option<String>,
    pub picture: Option<Picture>,
    pub summary: String,
    pub body: Vec<Span>,
    /// (key, label); "default" is clicking the notification.
    pub actions: Vec<(String, String)>,
    pub kind: Kind,
    /// Urgent (the spec's critical urgency; GTK's "urgent" priority): it
    /// stays on screen until it's dealt with, and comes through Do Not
    /// Disturb. How it arrives, not what it is: no stop sign for it.
    pub urgent: bool,
    /// 0–1, for progress.
    pub progress: Option<f32>,
    /// None: until dismissed.
    pub timeout: Option<Duration>,
    /// Keep it after an action is chosen.
    pub resident: bool,
    /// Not kept in the history once gone.
    pub transient: bool,
    /// No close box, and nobody puts it away: its sender takes it down,
    /// or it goes with its sender (`hint::NO_CLOSE`, only with
    /// `transient`).
    pub no_close: bool,
    /// None: silent.
    pub sound: Option<Sound>,
    pub category: Option<String>,
    /// It can be answered in place: the field's placeholder.
    pub reply: Option<String>,
    pub time: std::time::SystemTime,
    /// How it looks, beyond its kind (the `x-olo-*` hints; a website's
    /// colours).
    pub look: NoteLook,
    /// A website's: the browser it came through (`app_name` is the site).
    pub via: Option<String>,
    /// What shows the thing it's about (`x-olo-show`): arguments for its
    /// app's own program, for a click once it's no longer open there.
    pub show: Vec<String>,
    /// What its actions do once it's no longer open at its app
    /// (`x-olo-runs`): for an action's key, arguments for its app's own
    /// program (for a click, `show`).
    pub runs: Vec<(String, Vec<String>)>,
    /// Deskbar's notice that the session is ending, its sender checked to
    /// be the Deskbar installed beside this service (`Service::deskbar`):
    /// shown whatever Do Not Disturb, banners off or a quiet screen share
    /// say, with no sound, and never kept. Nothing a note says of itself
    /// makes one.
    pub own: bool,
}

impl Note {
    /// What action `key` does once the note is no longer open at its app.
    pub fn runs_for(&self, key: &str) -> Option<&[String]> {
        runs_for(&self.runs, &self.show, key, self.desktop_entry.as_deref())
    }

    /// Whether the note goes with its sender. One that says how far a
    /// job has come (a progress note, not kept) has nobody to finish it
    /// or take it down now, and one that stays until its job ends would
    /// stay for good (Slack's download as it goes, its Chrome quit). One
    /// with no close box goes too: nobody could put it away.
    pub fn unfinished(&self) -> bool {
        self.transient && (self.kind == Kind::Progress || self.no_close)
    }

    /// Its sender has gone: its buttons can't do anything now, but for
    /// those that run something of their own (`x-olo-runs`: Screenshot's
    /// Copy and Delete, its picture saved and its program gone); a click
    /// on it shows what it's about.
    pub fn no_longer_open(&mut self) {
        let (runs, show) = (&self.runs, &self.show);
        self.actions.retain(|(k, _)| k != "default" && runs_for(runs, show, k, self.desktop_entry.as_deref()).is_some());
        self.reply = None;
    }
}

/// What action `key` does once a note is no longer open at its app: a
/// click (`default`), what shows what it's about; another, what it said
/// that one runs.
pub fn runs_for<'a>(runs: &'a [(String, Vec<String>)], show: &'a [String], key: &str, entry: Option<&str>) -> Option<&'a [String]> {
    if key == "default" {
        return (!show.is_empty()).then_some(show);
    }
    // Calendar and To-Do use the same --show destination for a click
    // and for Show. Done and In an Hour need the original service.
    if key == "show" && matches!(crate::own_program(entry), Some("olo-calendar" | "olo-todo")) && crate::relaunch_allowed(entry, show) {
        return Some(show);
    }
    runs.iter().find(|(k, _)| k == key).map(|(_, args)| args.as_slice())
}

/// The most of `x-olo-runs` kept: actions, arguments each, bytes each.
const RUNS_MOST: (usize, usize, usize) = (16, 32, 4096);

/// Maximum number of targets accepted in one `ClearMany` D-Bus request
/// (`History::KEEP` is 200): checked at bus ingress before posting to the UI
/// or allocating collections.
pub const MAX_CLEAR_MANY: usize = 512;

/// Maximum batch id length accepted by `UndoClear`.
const MAX_BATCH_ID_LEN: usize = 128;

/// What the bus asks of the UI.
#[derive(Debug)]
pub enum In {
    Reconnected(Vec<Claim>),
    Show(Box<Note>),
    Close(u32),
    /// A connection that sent notifications left the bus (its unique
    /// name): what it sent can't be acted on there any more.
    SenderGone(String),
    /// Told once it has been done (so `List` reflects it).
    Control(Control, Option<Done>),
    /// An app's banners (by its desktop entry) off the screen as if their
    /// time had run out; `Done` once the screen no longer shows them.
    PutAway(String, Option<String>, Done),
    /// The producer has published its sharing status and is waiting to
    /// request its first frame.
    BeforeSharing(Done),
    /// A named notification sound for an app, with no card or history entry.
    Cue(String, Sound),
    /// Clear matching notification targets `(id, instance)` in one batch and
    /// one Undo step (never pinned, snoozed or waiting items; when `unread_only`
    /// is true, only notifications still unread in the Inbox and matching
    /// non-zero `instance`). Replies with `(cleared_ids, batch_id, persisted)`
    /// where `persisted` resolves once both atomic file writes finish on disk.
    ClearMany {
        targets: Vec<(u32, u64)>,
        unread_only: bool,
        reply: futures_channel::oneshot::Sender<(Vec<u32>, String, Option<futures_channel::oneshot::Receiver<()>>)>,
    },
    /// Undo the ClearMany batch identified by `batch`, reconciling against
    /// current archive and history membership. Replies with `(restored_ids,
    /// persisted)`.
    UndoClear {
        batch: String,
        reply: futures_channel::oneshot::Sender<(Vec<u32>, Option<futures_channel::oneshot::Receiver<()>>)>,
    },
}

/// Sent once the UI has done what it was asked.
pub type Done = futures_channel::oneshot::Sender<()>;

/// Asked over `com.olodesktop.Notifications1` (the CLI, Deskbar, agents).
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    /// Run action `key` ("default": what a click does).
    Invoke(u32, String),
    Dismiss(u32),
    ClearHistory,
    ShowHistory,
    /// Do Not Disturb on (for so many minutes; 0: until turned off) or off.
    DoNotDisturb(bool, u32),
    /// Mark one read (true) or unread.
    SetRead(u32, bool),
    MarkAllRead,
    /// Pin one (it stays put: no fading, no going with Clear All) or not.
    Pin(u32, bool),
    /// Out of sight for so many minutes, then back as new.
    Snooze(u32, u32),
    /// The person is looking at a page of this host in a browser.
    VisitedSite(String),
}

/// Why a notification went (the spec's reasons).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Expired = 1,
    Dismissed = 2,
    Closed = 3,
}

/// Which connection each live notification is (its sender's unique
/// name): only that one replaces it or closes it, and only that one is
/// told what's done with it (its actions, its closing). Anyone on the bus
/// can name a number; a note is its sender's.
/// Each note's owner with the generation of its claim: a note sent again
/// with its number (replacing itself) is a new generation, and a close
/// queued for the one before (`BusSignal::Closed`) neither reaches nor
/// lets go of the new one.
#[derive(Default)]
pub(crate) struct Owners {
    by_id: HashMap<u32, (String, u64)>,
    next_gen: u64,
}

impl Owners {
    /// Whether `sender` may replace or close note `id`: only its own, now.
    /// (A number nobody owns, none sent on this run, its sender gone, or a
    /// GTK app's, is nobody's to take: the asker gets a number of its own.)
    pub(crate) fn may(&self, id: u32, sender: Option<&str>) -> bool {
        sender.is_some_and(|s| self.by_id.get(&id).is_some_and(|(owner, _)| owner == s))
    }

    /// Note `id` is `sender`'s from now, a new generation (returned; 0 for
    /// nobody's).
    pub(crate) fn claim(&mut self, id: u32, sender: Option<String>) -> u64 {
        match sender {
            Some(s) => {
                self.next_gen += 1;
                self.by_id.insert(id, (s, self.next_gen));
                self.next_gen
            }
            None => {
                self.by_id.remove(&id);
                0
            }
        }
    }

    /// The connection note `id` is told of things on, and its generation.
    pub(crate) fn of(&self, id: u32) -> Option<(&str, u64)> {
        self.by_id.get(&id).map(|(s, g)| (s.as_str(), *g))
    }

    /// Note `id`'s generation `generation` closed: let go of, if it's still that
    /// one (a newer generation stays its sender's).
    pub(crate) fn retire(&mut self, id: u32, generation: u64) {
        if self.by_id.get(&id).is_some_and(|(_, g)| *g == generation) {
            self.by_id.remove(&id);
        }
    }

    /// `sender` left the bus: its notes are nobody's.
    pub(crate) fn gone(&mut self, sender: &str) {
        self.by_id.retain(|_, (s, _)| s != sender);
    }
}

pub(crate) type SharedOwners = std::sync::Arc<olo_sync::Mutex<Owners>>;

/// The bus and unique names that owned live history entries before
/// re-exec. The uid distinguishes a saved entry from a reused number.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Handoff {
    pub bus: String,
    pub notes: HashMap<u32, (u64, String)>,
    pub next: u32,
}

#[derive(Debug)]
pub struct Claim {
    pub id: u32,
    pub uid: u64,
    pub sender: String,
    pub generation: u64,
}

struct Service {
    next: std::sync::Arc<AtomicU32>,
    /// The connections that have sent notifications (their unique
    /// names): only their leaving is told to the UI.
    senders: Senders,
    owners: SharedOwners,
    /// Ids by (sender, app, tag) for the hints that say "replace the last
    /// one with this tag" (volume and brightness pop-ups, a download's
    /// progress): each sender's own (two senders of one app and tag each
    /// took the other's place in turn, and a new note came each time).
    tags: olo_sync::Mutex<HashMap<(Option<String>, String, String), u32>>,
    prepare: std::sync::Arc<dyn Fn(&Note) + Send + Sync>,
    to_ui: Box<dyn Fn(In) + Send + Sync>,
    /// The bus the service is on (None: the session's), for `checks`.
    address: Option<String>,
    /// A connection of its own for asking the bus who a sender is,
    /// opened the first time it's needed: the service's own is busy
    /// answering the note, and a call on it from here never returned.
    checks: olo_sync::Mutex<Option<zbus::blocking::Connection>>,
    /// Whether each sender is Deskbar, once asked, while it is followed
    /// (`senders`; forgotten as it leaves the bus, its unique name never
    /// given again).
    deskbars: Deskbars,
}

/// What we can do, for GetCapabilities.
pub const CAPABILITIES: &[&str] = &[
    "actions",
    "body",
    "body-hyperlinks",
    "body-markup",
    "icon-static",
    "inline-reply",
    "persistence",
    "sound",
    "x-canonical-private-synchronous",
    "x-olo-progress",
    "x-olo-look",
    olo_protocol::notifications::CAPTURE_HOLD,
];

type Work = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Pending {
    count: usize,
    senders: HashMap<Option<String>, std::collections::VecDeque<Work>>,
}

/// Both notification interfaces share a bus connection. A slow picture
/// must leave it free to deliver a disconnect and other apps' calls.
/// Keep each connection's replacements and closes in order.
#[derive(Clone, Default)]
pub(crate) struct Requests(std::sync::Arc<olo_sync::Mutex<Pending>>);

impl Requests {
    pub(crate) async fn run<T: Send + 'static>(&self, header: zbus::message::Header<'_>, work: impl FnOnce(Option<String>) -> T + Send + 'static) -> zbus::fdo::Result<T> {
        let sender = header.sender().map(ToString::to_string);
        let (reply, answer) = futures_channel::oneshot::channel();
        let start = {
            let mut pending = self.0.lock().unwrap();
            // Bound the number of image payloads we keep, and leave
            // room for other apps when one floods the bus.
            if pending.count >= 64 || pending.senders.get(&sender).is_some_and(|q| q.len() >= 16) {
                return Err(zbus::fdo::Error::LimitsExceeded("Too many notifications pending".into()));
            }
            pending.count += 1;
            let first = !pending.senders.contains_key(&sender);
            let from = sender.clone();
            pending.senders.entry(sender.clone()).or_default().push_back(Box::new(move || {
                let _ = reply.send(work(from));
            }));
            first
        };
        if start {
            let requests = self.clone();
            olo_kit::app_kit::pool::run(move || requests.deliver(sender)).detach();
        }
        answer.await.map_err(|_| zbus::fdo::Error::Failed("Notification delivery stopped".into()))
    }

    fn deliver(&self, sender: Option<String>) {
        let mut pending = self.0.lock().unwrap();
        while let Some(job) = pending.senders.get_mut(&sender).and_then(|q| q.pop_front()) {
            drop(pending);
            job();
            pending = self.0.lock().unwrap();
            pending.count -= 1;
        }
        pending.senders.remove(&sender);
    }
}

struct Standard {
    requests: Requests,
    service: std::sync::Arc<Service>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Standard {
    fn get_capabilities(&self) -> Vec<&'static str> {
        CAPABILITIES.to_vec()
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> zbus::fdo::Result<u32> {
        let service = self.service.clone();
        self.requests.run(header, move |sender| service.notify_from(sender, app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout)).await
    }

    /// Closes note `id` if it's the asker's (another's, or one nobody owns
    /// now, is left alone).
    async fn close_notification(&self, #[zbus(header)] header: zbus::message::Header<'_>, id: u32) -> zbus::fdo::Result<()> {
        let service = self.service.clone();
        self.requests
            .run(header, move |sender| {
                if service.owners.lock().unwrap().may(id, sender.as_deref()) {
                    (service.to_ui)(In::Close(id));
                }
            })
            .await
    }

    fn get_server_information(&self) -> (&'static str, &'static str, &'static str, &'static str) {
        ("Olo", "Olo", env!("CARGO_PKG_VERSION"), "1.2")
    }
}

impl Service {
    /// A note from `sender` (its unique name on the bus), as `Notify`
    /// gives it.
    #[allow(clippy::too_many_arguments)]
    fn notify_from(
        &self,
        sender: Option<String>,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let tag = ["x-canonical-private-synchronous", "synchronous", "x-dunst-stack-tag"]
            .iter()
            .find_map(|k| hints.get(*k).and_then(|v| String::try_from(v.try_clone().ok()?).ok()))
            .filter(|t| !t.is_empty());
        // (Followed from now, before anything else: one that leaves while
        // its note is read is heard leaving. One that left before its first
        // note was read was never heard: the bus is asked if it's there, at
        // each of its notes until the bus has said it is.)
        let asks = sender.as_ref().is_some_and(|s| !*self.senders.lock().unwrap().entry(s.clone()).or_insert(false));
        let on_bus = match &sender {
            Some(s) if asks => self.on_bus(s),
            _ => OnBus::Present,
        };
        let key = tag.map(|t| (sender.clone(), app_name.clone(), t));
        // (Its number is chosen once its sender is known to be there.)
        let mut note = note(0, false, app_name, app_icon, summary, body, actions, &hints, expire_timeout);
        // (Only a note shaped as Deskbar's session notice is asked about:
        // no other note costs the bus a call.)
        if note.no_close && note.look.answers && sender.as_deref().is_some_and(|s| self.deskbar(s)) {
            note.own = true;
            note.sound = None;
        }
        // (The bus couldn't say if its sender is there: one gone already
        // would leave a note nobody could put away. Deskbar's notice keeps
        // its own: the bus said who sent it.)
        if on_bus == OnBus::Unknown && !note.own {
            note.no_close = false;
        }
        // A slow read of the sharing state must leave other senders
        // free to disconnect. Recheck this sender after the read.
        (self.prepare)(&note);
        // (Under the senders' lock, as their leaving is told: the UI hears
        // of the note before its sender's leaving, or as a note whose
        // sender has gone. Before, a note read as its sender left was
        // claimed for it after its notes were let go of, and one with no
        // close box stayed with nobody to take it down.)
        let mut senders = self.senders.lock().unwrap();
        match sender {
            Some(s) if on_bus == OnBus::Gone || !senders.contains_key(&s) => {
                senders.remove(&s);
                self.deskbars.lock().unwrap().remove(&s);
                // (Its notes are nobody's now, as its leaving would have
                // made them (`follow_senders`): those it sent while the bus
                // couldn't say it was there too. This one has a number of
                // its own, nobody's: nothing of it is told.)
                self.owners.lock().unwrap().gone(&s);
                note.id = self.next.fetch_add(1, Ordering::Relaxed);
                let id = note.id;
                if !note.unfinished() {
                    note.no_longer_open();
                    note.sender = Some(s.clone());
                    (self.to_ui)(In::Show(Box::new(note)));
                }
                // (What the UI keeps of it: no longer open at its app.)
                (self.to_ui)(In::SenderGone(s));
                id
            }
            sender => {
                if on_bus == OnBus::Present
                    && let Some(s) = &sender
                {
                    senders.insert(s.clone(), true);
                }
                // (Its number chosen and claimed under the one lock, as a
                // close lets go of a number (`told_to`): a note it replaces
                // whose close is already on its way gives this one a number
                // of its own. Only the sender's own note, live now, is its
                // to replace; any other number, another's, one nobody owns,
                // one a stale replace names that is the next to come, gets
                // a number of its own. Before, a connection naming a number
                // took that note over.)
                let mut owners = self.owners.lock().unwrap();
                let mut id = if replaces_id != 0 && owners.may(replaces_id, sender.as_deref()) { replaces_id } else { 0 };
                let mut tags = self.tags.lock().unwrap();
                if id == 0
                    && let Some(k) = &key
                {
                    id = tags.get(k).copied().filter(|&t| owners.may(t, sender.as_deref())).unwrap_or(0);
                }
                note.replaces = id != 0;
                if id == 0 {
                    id = self.next.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(k) = key {
                    tags.insert(k, id);
                }
                drop(tags);
                note.id = id;
                note.generation = owners.claim(id, sender.clone());
                drop(owners);
                note.sender = sender;
                (self.to_ui)(In::Show(Box::new(note)));
                id
            }
        }
    }

    /// Whether `sender` is the Deskbar installed beside this service, by
    /// what the bus knows of its connection (its user, and its process
    /// held by a pidfd), never by what a note says: any program can set
    /// a hint. Asked once a sender.
    fn deskbar(&self, sender: &str) -> bool {
        if let Some(known) = self.deskbars.lock().unwrap().get(sender) {
            return *known;
        }
        // (A check the bus couldn't answer is kept for nobody: the next
        // such note asks again.)
        let Some(is) = self.ask_deskbar(sender) else { return false };
        // (Kept only while the sender is followed, under the same lock as
        // its leaving: it is forgotten as it goes, never kept after.)
        let senders = self.senders.lock().unwrap();
        if senders.contains_key(sender) {
            self.deskbars.lock().unwrap().insert(sender.to_owned(), is);
        }
        is
    }

    /// The connection on which the bus is asked about a note's sender,
    /// made at the first asking.
    fn checks(&self) -> olo_sync::MutexGuard<'_, Option<zbus::blocking::Connection>> {
        let mut checks = self.checks.lock().unwrap();
        if checks.is_none() {
            let builder = match &self.address {
                Some(a) => zbus::blocking::connection::Builder::address(a.as_str()),
                None => zbus::blocking::connection::Builder::session(),
            };
            *checks = builder.and_then(|b| b.method_timeout(CALL_TIMEOUT).build()).inspect_err(|e| tracing::warn!("notifications: no connection to ask the bus who sent a note: {e}")).ok();
        }
        checks
    }

    /// Whether `sender` is on the bus still. A connection the call broke
    /// on is let go of, and the next asking connects again.
    fn on_bus(&self, sender: &str) -> OnBus {
        let Ok(name) = zbus::names::BusName::try_from(sender) else { return OnBus::Unknown };
        let mut checks = self.checks();
        let Some(conn) = checks.as_ref() else { return OnBus::Unknown };
        match zbus::blocking::fdo::DBusProxy::new(conn).map_err(zbus::fdo::Error::ZBus).and_then(|bus| bus.name_has_owner(name)) {
            Ok(true) => OnBus::Present,
            Ok(false) => OnBus::Gone,
            Err(e) => {
                tracing::info!(sender, "notifications: the bus didn't say if a note's sender is there: {e}");
                if broken(&e) {
                    *checks = None;
                }
                OnBus::Unknown
            }
        }
    }

    /// Whether `sender` is Deskbar, as the bus says (None: it couldn't be
    /// asked, or didn't answer).
    fn ask_deskbar(&self, sender: &str) -> Option<bool> {
        let name = zbus::names::BusName::try_from(sender).ok()?;
        let mut checks = self.checks();
        let conn = checks.as_ref()?;
        let creds = match zbus::blocking::fdo::DBusProxy::new(conn).map_err(zbus::fdo::Error::ZBus).and_then(|bus| bus.get_connection_credentials(name)) {
            Ok(creds) => creds,
            Err(e) => {
                tracing::info!(sender, "notifications: the bus didn't say who sent a note: {e}");
                // (Let go of, as in `on_bus`; the bus's own answer, a
                // sender gone, says nothing of the connection.)
                if broken(&e) {
                    *checks = None;
                }
                return None;
            }
        };
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        // (A bus that gives no pidfd says nothing for sure: the number
        // alone could name another process by now.)
        let Some(pidfd) = creds.process_fd().filter(|_| creds.unix_user_id() == Some(me)) else { return Some(false) };
        is_deskbar(pidfd)
    }
}

/// What the bus says of a note's sender.
#[derive(Clone, Copy, PartialEq, Debug)]
enum OnBus {
    Present,
    Gone,
    /// The bus couldn't be asked, or gave no answer.
    Unknown,
}

/// Whether a call failed on its connection (broken, or no answer in
/// time) rather than with the bus's own error reply.
fn broken(e: &zbus::fdo::Error) -> bool {
    matches!(e, zbus::fdo::Error::ZBus(e) if !matches!(e, zbus::Error::MethodError(..)))
}

/// Whether the process `pidfd` holds is the Deskbar beside this service.
/// Its number is read from the pidfd, its program from that number, and
/// then the pidfd must still be of a live process: the number was its
/// own while the program was read, not another's it was given since.
/// None where this computer couldn't say for a moment (no file could be
/// opened): the next note asks again.
fn is_deskbar(pidfd: &zbus::zvariant::OwnedFd) -> Option<bool> {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::ffi::OsStrExt;
    let fd = pidfd.as_fd();
    // (Our own descriptor's: a failure to read it is ours.)
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    // (Ended, or in another namespace: not the Deskbar beside us.)
    let Some(pid) = info.lines().find_map(|l| l.strip_prefix("Pid:")).and_then(|p| p.trim().parse::<i32>().ok()).filter(|p| *p > 0) else { return Some(false) };
    let theirs = match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => path,
        // (Gone, or a program not ours to read: not Deskbar.)
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) || e.raw_os_error() == Some(libc::ESRCH) => return Some(false),
        Err(_) => return None,
    };
    // (Beside this service, as `passwords_link::sibling` has it: the
    // installed copy may have been replaced by an upgrade since it ran.)
    let mine = std::env::current_exe().ok()?;
    let name = theirs.file_name().map(|n| n.as_bytes()).unwrap_or_default();
    let name = name.strip_suffix(b" (deleted)").unwrap_or(name);
    if theirs.parent() != mine.parent() || name != b"olo-deskbar" {
        return Some(false);
    }
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, valid for the call; a timeout of 0 never waits.
    match unsafe { libc::poll(&mut poll, 1, 0) } {
        // (Still running: the number was its own.)
        0 => Some(true),
        // (Readable: the process has ended.)
        1 => Some(false),
        _ => None,
    }
}

/// `com.olodesktop.Notifications1`: what is on screen and in the history, and
/// acting on it.
pub(crate) struct Controls {
    senders: Senders,
    /// `List`'s answer, kept current by the UI.
    snapshot: std::sync::Arc<olo_sync::Mutex<String>>,
    /// `ListArchived`'s.
    archived: std::sync::Arc<olo_sync::Mutex<String>>,
    to_ui: std::sync::Arc<dyn Fn(In) + Send + Sync>,
}

impl Controls {
    pub(crate) fn new(snapshot: std::sync::Arc<olo_sync::Mutex<String>>, archived: std::sync::Arc<olo_sync::Mutex<String>>, to_ui: std::sync::Arc<dyn Fn(In) + Send + Sync>) -> Self {
        Controls { snapshot, archived, to_ui, senders: Default::default() }
    }
}

#[zbus::interface(name = "com.olodesktop.Notifications1")]
impl Controls {
    /// JSON: `{"quiet": bool, "unread": n, "notifications": [...]}`, oldest
    /// first; each with its id, app, summary, text, actions, kind, time,
    /// whether it is `unread`, still `live` at its app (actions can run)
    /// and `shown` on screen, its `look` (the `x-olo-*` hints), `via` (a
    /// website's browser) and `strength` (how faded: 1 new, 0 gone).
    fn list(&self) -> String {
        self.snapshot.lock().unwrap().clone()
    }

    /// JSON: `{"archived": [...]}`, oldest first: what has left the
    /// history (faded away, dismissed, cleared, forgotten), each as
    /// `List` gives one, with `archived` (when it went, seconds since
    /// the epoch). Kept for 30 days, the last 1000.
    fn list_archived(&self) -> String {
        self.archived.lock().unwrap().clone()
    }

    // Each returns once the UI has done it, so a `List` straight after
    // shows the change.

    async fn invoke(&self, id: u32, action: String) {
        self.ask(Control::Invoke(id, action)).await
    }

    async fn dismiss(&self, id: u32) {
        self.ask(Control::Dismiss(id)).await
    }

    /// Clear matching `(id, instance)` targets in one batch and one Undo step,
    /// skipping pinned, snoozed, missing and waiting items. When `unread_only`
    /// is true (Deskbar's Inbox), only notifications still unread in the Inbox
    /// whose `uid` matches non-zero `instance` are cleared; when false (CLI),
    /// read history entries are eligible too. Returns the ids actually cleared
    /// and a globally unique batch id (empty string if nothing was cleared).
    async fn clear_many(&self, targets: Vec<(u32, u64)>, unread_only: bool) -> zbus::fdo::Result<(Vec<u32>, String)> {
        if targets.len() > MAX_CLEAR_MANY {
            return Err(zbus::fdo::Error::InvalidArgs(format!("ClearMany accepts at most {MAX_CLEAR_MANY} targets, got {}", targets.len())));
        }
        if targets.is_empty() {
            return Ok((Vec::new(), String::new()));
        }
        let (reply, applied) = futures_channel::oneshot::channel();
        (self.to_ui)(In::ClearMany { targets, unread_only, reply });
        let Ok((cleared, batch, persisted)) = applied.await else {
            return Ok((Vec::new(), String::new()));
        };
        if let Some(persisted) = persisted {
            let _ = persisted.await;
        }
        Ok((cleared, batch))
    }

    /// Undo the ClearMany batch identified by `batch`, putting back exactly
    /// those entries of that batch that are still among the cleared and not
    /// already back in the history. Independent of History's Undo stack.
    /// Returns the ids actually put back.
    async fn undo_clear(&self, batch: String) -> zbus::fdo::Result<Vec<u32>> {
        if batch.is_empty() || batch.len() > MAX_BATCH_ID_LEN {
            return Ok(Vec::new());
        }
        let (reply, applied) = futures_channel::oneshot::channel();
        (self.to_ui)(In::UndoClear { batch, reply });
        let Ok((restored, persisted)) = applied.await else {
            return Ok(Vec::new());
        };
        if let Some(persisted) = persisted {
            let _ = persisted.await;
        }
        Ok(restored)
    }

    /// The banners of the app with `desktop_entry` (`olo-screenshot`) off
    /// the screen now, as if their time had run out: still in the list,
    /// unread, still open at their app. Returns once the screen no longer
    /// shows them (the banners drawn without them, and that on the
    /// screen; their surface gone with the last of them). Whatever is
    /// about to take a picture of the screen asks it, so that its own
    /// banner isn't in it: Screenshot's, of the picture before. Other
    /// apps' banners stay (a picture of one may be what's wanted). An
    /// error if they weren't seen to go (within a second: frames no
    /// longer coming), so that the asker knows.
    async fn put_away(&self, desktop_entry: String) -> zbus::fdo::Result<()> {
        if desktop_entry.is_empty() || desktop_entry.len() > 256 {
            return Err(zbus::fdo::Error::InvalidArgs("no such app".into()));
        }
        let (done, applied) = futures_channel::oneshot::channel();
        (self.to_ui)(In::PutAway(desktop_entry, None, done));
        applied.await.map_err(|_| zbus::fdo::Error::Failed("its banners weren't seen off the screen".into()))
    }

    /// The caller keeps this connection open while the compositor
    /// takes the picture. A disconnect releases only this capture.
    async fn begin_capture(&self, desktop_entry: String, #[zbus(header)] header: zbus::message::Header<'_>, #[zbus(connection)] conn: &zbus::Connection) -> zbus::fdo::Result<()> {
        if desktop_entry.is_empty() || desktop_entry.len() > 256 {
            return Err(zbus::fdo::Error::InvalidArgs("no such app".into()));
        }
        let sender = header.sender().ok_or_else(|| zbus::fdo::Error::Failed("no capture connection".into()))?;
        let bus = zbus::fdo::DBusProxy::new(conn).await?;
        self.senders.lock().unwrap().entry(sender.to_string()).or_insert(false);
        let present = bus.name_has_owner(sender.clone().into()).await;
        let (done, applied) = futures_channel::oneshot::channel();
        {
            // The caller can leave before this method runs. Subscribe
            // before checking, then post in order with SenderGone.
            let mut senders = self.senders.lock().unwrap();
            if !present? || !senders.contains_key(sender.as_str()) {
                senders.remove(sender.as_str());
                return Err(zbus::fdo::Error::Failed("capture connection closed".into()));
            }
            (self.to_ui)(In::PutAway(desktop_entry, Some(sender.to_string()), done));
        }
        applied.await.map_err(|_| zbus::fdo::Error::Failed("its banners weren't seen off the screen".into()))
    }

    async fn before_sharing(&self) -> zbus::fdo::Result<()> {
        let (done, applied) = futures_channel::oneshot::channel();
        (self.to_ui)(In::BeforeSharing(done));
        applied.await.map_err(|_| zbus::fdo::Error::Failed("could not confirm a quiet screen for sharing".into()))
    }

    fn play_cue(&self, app: String, name: String, volume: u8) -> zbus::fdo::Result<()> {
        if app.is_empty() || app.len() > 256 || name.is_empty() || name.len() > 128 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') || volume > 100 {
            return Err(zbus::fdo::Error::InvalidArgs("Invalid notification sound.".into()));
        }
        if volume > 0 {
            (self.to_ui)(In::Cue(app, Sound::NamedAt(name, volume)));
        }
        Ok(())
    }

    async fn clear_history(&self) {
        self.ask(Control::ClearHistory).await
    }

    async fn show_history(&self) {
        self.ask(Control::ShowHistory).await
    }

    /// Mark one read (as a click on it does), or unread again.
    async fn set_read(&self, id: u32, read: bool) {
        self.ask(Control::SetRead(id, read)).await
    }

    async fn mark_all_read(&self) {
        self.ask(Control::MarkAllRead).await
    }

    /// On for `minutes` (0: until turned off), or off.
    async fn set_do_not_disturb(&self, on: bool, minutes: u32) {
        self.ask(Control::DoNotDisturb(on, minutes)).await
    }

    /// Pin one (it stays put until unpinned), or unpin it.
    async fn set_pinned(&self, id: u32, pinned: bool) {
        self.ask(Control::Pin(id, pinned)).await
    }

    /// Put one away for `minutes`; then it comes back as new.
    async fn snooze(&self, id: u32, minutes: u32) {
        self.ask(Control::Snooze(id, minutes)).await
    }

    /// The person is looking at a page of `host` in a browser (its tab
    /// showing, its window in front: Olo's Chrome says so as it
    /// happens): that site's notifications are read, as an app's are
    /// when its window is gone to.
    async fn visited_site(&self, host: String) {
        self.ask(Control::VisitedSite(host)).await
    }
}

impl Controls {
    /// Hand `c` to the UI and wait, without holding up the bus, until it
    /// has been done (or the UI has gone).
    async fn ask(&self, c: Control) {
        let (done, applied) = futures_channel::oneshot::channel();
        (self.to_ui)(In::Control(c, Some(done)));
        let _ = applied.await;
    }
}

/// A Notify call as the UI wants it.
#[allow(clippy::too_many_arguments)]
pub fn note(id: u32, replaces: bool, app_name: String, app_icon: String, summary: String, body: String, actions: Vec<String>, hints: &HashMap<String, OwnedValue>, expire_timeout: i32) -> Note {
    let hint = |k: &str| hints.get(k);
    let text = |k: &str| hint(k).and_then(|v| String::try_from(v.try_clone().ok()?).ok()).filter(|s| !s.is_empty());
    let flag = |k: &str| hint(k).and_then(|v| bool::try_from(v).ok().or_else(|| u8::try_from(v).ok().map(|u| u != 0))).unwrap_or(false);
    let urgency = hint("urgency").and_then(|v| u8::try_from(v).ok()).unwrap_or(1);
    let picture = ["image-data", "image_data", "icon_data"].iter().find_map(|k| hint(k).and_then(picture));
    let path_hint = ["image-path", "image_path"].iter().find_map(|k| text(k));
    // A picture given as a file: shown as one, like image-data (and not
    // the icon too: that's an icon's name).
    let file = path_hint.as_deref().and_then(picture_file);
    // (A file that wasn't a picture isn't the icon either: only a theme
    // icon's name given there is. A file's icon, `app_icon`'s, is read as
    // a picture is: `pictures::paint_file_icon`.)
    let path_hint = path_hint.filter(|p| file.is_none() && local_path(p).is_none());
    let picture = picture.or(file);
    let desktop_entry = text("desktop-entry");
    let icon = [path_hint, Some(app_icon)]
        .into_iter()
        .flatten()
        .map(|s| s.strip_prefix("file://").map(str::to_owned).unwrap_or(s))
        .find(|s| !s.is_empty())
        .or_else(|| desktop_entry.as_deref().and_then(olo_xdg::icon_for_app));
    // (Each label on one line: a line break in one made its button two
    // lines high.)
    let mut actions: Vec<(String, String)> = actions.chunks(2).filter_map(|p| Some((p.first()?.clone(), olo_kit::style::one_line(p.get(1)?).into_owned()))).collect();
    // KDE's inline reply: an action named so, answered with text.
    let reply = actions.iter().position(|(k, _)| k == "inline-reply").map(|i| {
        let (_, label) = actions.remove(i);
        text("x-kde-reply-placeholder-text").unwrap_or(if label.is_empty() { "Reply".into() } else { label })
    });
    // Senders that give no name (the GTK portal's): the desktop entry's.
    let app_name = match &desktop_entry {
        Some(e) if app_name.trim().is_empty() => crate::gtk::app_name(e),
        _ => app_name,
    };
    let progress = hint("value").and_then(|v| i32::try_from(v).ok().or_else(|| u32::try_from(v).ok().map(|u| u.min(100) as i32))).map(|v| v.clamp(0, 100) as f32 / 100.0);
    let category = text("category");
    let kind = match text("x-olo-type").as_deref() {
        Some("important") => Kind::Important,
        Some("error") => Kind::Error,
        Some("progress") => Kind::Progress,
        Some("information") => Kind::Information,
        _ if progress.is_some() => Kind::Progress,
        // (The spec's own way to say something went wrong: "device.error",
        // "network.error", "transfer.error", "im.error".)
        _ if category.as_deref().is_some_and(|c| c.ends_with(".error")) => Kind::Error,
        // Critical urgency is how pressing it is, not that it's an error:
        // a call, an alarm, a battery about to die. It wants attention.
        _ if urgency >= 2 => Kind::Important,
        _ if category.as_deref().is_some_and(|c| c.starts_with("im.") || c == "call" || c.starts_with("call.")) => Kind::Important,
        _ => Kind::Information,
    };
    let urgent = urgency >= 2;
    let sound = if flag("suppress-sound") || urgency == 0 || kind == Kind::Progress {
        None
    } else if let Some(f) = text("sound-file") {
        Some(Sound::File(f.strip_prefix("file://").unwrap_or(&f).into()))
    } else if let Some(n) = text("sound-name") {
        match hint(hint::SOUND_VOLUME).and_then(|v| u8::try_from(v).ok()) {
            Some(0) => None,
            Some(volume @ 1..=99) => Some(Sound::NamedAt(n, volume)),
            _ => Some(Sound::Name(n)),
        }
    } else {
        Some(Sound::Default)
    };
    // The picture it shows large and the file it's about: each a path or
    // a file:// URI of this computer's ([`local_path`]). The picture's
    // size from its file's header, and the file as it is now, here off
    // the UI thread: what shows, and what's dragged out, is this file,
    // not another given its name later. (Opened without waiting, and
    // only a file of its own read: a pipe given as a picture would have
    // held this thread, and every note after it, for ever.) A picture
    // that isn't there isn't shown, rather than its place for good.
    // Either is known as itself only if it's a file of its own, not a link
    // to another (what's dragged out is the very file, `banners::
    // draggable`; a link's picture is shown, never handed on), and the
    // file only if it's what its sender says it wrote (`x-olo-file-id`:
    // another given its name between the save and the note isn't it).
    let own = |p: &str| std::fs::symlink_metadata(p).ok().filter(|m| m.file_type().is_file()).map(|m| FileId::of_meta(&m));
    let file = text(hint::FILE).as_deref().and_then(local_path);
    // (Said, it must be read: one said but not readable matches nothing,
    // rather than taken as never said.)
    let said = hint(hint::FILE_ID).map(|_| text(hint::FILE_ID).as_deref().and_then(FileId::parse));
    let file_id = file.as_deref().and_then(own).filter(|id| said.is_none_or(|said| said == Some(*id)));
    // For a screenshot, the receipt also identifies the preview. A
    // recording's poster has a different path and its own identity.
    let (image, image_id, image_size) = text(hint::IMAGE)
        .as_deref()
        .and_then(local_path)
        .and_then(|path| {
            let required = if file.as_ref() == Some(&path) && said.is_some() { Some(file_id?) } else { None };
            let opened = crate::pictures::open_file(&path, required)?;
            let id = FileId::of_file(&opened).filter(|id| own(&path) == Some(*id));
            if required.is_some() && id != required {
                return None;
            }
            Some((Some(path), id, crate::pictures::file_size(opened)))
        })
        .unwrap_or_default();
    // (Its file known as it came, a file of its own: the first drag of its
    // picture needn't look again, `pictures::checked_file`.)
    if let (Some(path), Some(id)) = (file.as_deref(), file_id) {
        crate::pictures::seed_checked(path, id);
    }
    let look = NoteLook {
        shown_only: flag(hint::SHOWN_ONLY),
        answers: flag(hint::ANSWERS),
        live_target: flag(hint::LIVE_TARGET) && actions.iter().any(|(key, _)| key == "default"),
        accent: text(hint::ACCENT).as_deref().and_then(olo_protocol::notifications::parse_color),
        subtitle: text(hint::SUBTITLE),
        badge: text(hint::BADGE),
        fields: hint(hint::FIELDS).map(fields).unwrap_or_default(),
        image_size,
        image_id,
        file_id,
        recording: None,
        file,
        image,
        length: hint(hint::LENGTH).and_then(|v| u32::try_from(v).ok()),
        // (One of its actions, if it names one.)
        apart: text(hint::APART).filter(|k| k != "default" && actions.iter().any(|(a, _)| a == k)),
        style: text(hint::STYLE).as_deref().and_then(NoteStyle::parse).unwrap_or(if kind == Kind::Important && category.as_deref().is_some_and(|c| c.starts_with("im.")) {
            NoteStyle::Message
        } else {
            NoteStyle::Standard
        }),
        size: text(hint::SIZE).as_deref().and_then(CardSize::parse).unwrap_or_default(),
        source: text(hint::SOURCE),
    };
    // (One that can be answered goes in its time too, as a message's
    // banner does on a Mac, to the history: it stays while it's being
    // answered. Telegram's stayed on the screen for good.)
    let timeout = match expire_timeout {
        0 => None,
        _ if kind == Kind::Error || urgent => None,
        t if t < 0 => Some(DEFAULT_TIMEOUT),
        t => Some(Duration::from_millis(t as u64)),
    };
    let output = text(hint::OUTPUT).filter(|name| {
        name.len() <= 255
            && !name.contains(char::is_control)
            && reply.is_none()
            && desktop_entry.as_deref().is_some_and(|e| e.trim_end_matches(".desktop") == "olo-screenshot")
            && file_id.is_some()
            && said == Some(file_id)
    });
    let mut note = Note {
        id,
        sender: None,
        generation: 0,
        replaces,
        app_name,
        desktop_entry,
        output,
        icon,
        picture,
        summary: markup::plain(&markup::parse(&summary)),
        body: markup::parse(&body),
        actions,
        kind,
        urgent,
        progress,
        timeout,
        resident: flag("resident"),
        transient: flag("transient"),
        no_close: flag("transient") && flag(hint::NO_CLOSE),
        sound,
        category,
        reply,
        time: std::time::SystemTime::now(),
        look,
        via: None,
        show: hint(olo_protocol::notifications::hint::SHOW).and_then(words).unwrap_or_default(),
        runs: Vec::new(),
        own: false,
    };
    note.runs = hint(hint::RUNS).map(|v| runs(v, &note.actions)).unwrap_or_default();
    // (What a click does, said there: what shows what it's about.)
    if note.show.is_empty()
        && let Some(at) = note.runs.iter().position(|(k, _)| k == "default")
    {
        note.show = note.runs.remove(at).1;
    }
    // Only what its app is started again with for a note, and for each
    // action its own ([`crate::relaunch_for`]: Screenshot's Open never runs
    // its Delete, and only on the note's own file as it came): kept,
    // nothing else is.
    let entry = note.desktop_entry.as_deref();
    let (file, file_id) = (note.look.file.clone(), note.look.file_id);
    if !crate::relaunch_for(entry, "default", &note.show, file.as_deref(), file_id) {
        note.show.clear();
    }
    note.runs.retain(|(key, args)| crate::relaunch_for(entry, key, args, file.as_deref(), file_id));
    // (Screenshot's actions said as what they do, whatever a note that
    // says it's Screenshot's calls them: Delete is never shown as Open.)
    if crate::own_program(entry) == Some("olo-screenshot") {
        if !note.show.is_empty()
            && !note.look.shown_only
            && note.look.image_id.is_some()
            && let (Some(path), Some(id), Some(Some(_))) = (file.as_deref(), file_id, said)
            && !olo_protocol::notifications::shows_as_media(std::path::Path::new(path))
        {
            note.look.recording = saved_recording(path, id);
        }
        let runs: Vec<String> = note.runs.iter().map(|(k, _)| k.clone()).collect();
        for (key, label) in note.actions.iter_mut() {
            if let Some(said) = runs.contains(key).then(|| crate::screenshot_label(key)).flatten() {
                *label = said.to_owned();
            }
        }
    }
    // A website's, through a browser: the site's own.
    crate::web::adopt(&mut note);
    note
}

/// A sender can supply both a poster and a duration for any path.
/// Check the recording itself through the descriptor matching the receipt.
fn saved_recording(path: &str, id: FileId) -> Option<olo_protocol::notifications::SavedRecording> {
    use olo_protocol::notifications::SavedRecording;
    use std::os::{fd::AsRawFd as _, unix::fs::FileExt as _};
    let file = crate::pictures::open_file(path, Some(id))?;
    let mut header = [0; 12];
    file.read_exact_at(&mut header, 0).ok()?;
    if matches!(&header[..6], b"GIF87a" | b"GIF89a") {
        let (w, h) = crate::pictures::file_size(file)?;
        return (w > 0 && h > 0).then_some(SavedRecording::Gif);
    }
    if &header[4..8] != b"ftyp" {
        return None;
    }
    let held = std::path::PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let video = olo_preview::video::probe(&olo_preview::input::Input::file(&held)).ok()?;
    (video.picture && video.width > 0 && video.height > 0).then_some(SavedRecording::Mp4)
}

/// `x-olo-runs` (`a{sas}`): what each of its actions does once it's no
/// longer open at its app, for the actions it has (`default` among them),
/// in their order; within bounds (`RUNS_MOST`), the rest left out. Each
/// looked at where it lies in the message, and only what's kept copied:
/// what's left out costs nothing.
fn runs(v: &OwnedValue, actions: &[(String, String)]) -> Vec<(String, Vec<String>)> {
    use zbus::zvariant::Value;
    let (keys, _, _) = RUNS_MOST;
    let Value::Dict(map) = &**v else { return Vec::new() };
    // (The actions it has, looked up once each; a key longer than any of
    // theirs, or more entries than could matter, aren't looked at.)
    let place: HashMap<&str, usize> = actions.iter().enumerate().map(|(i, (k, _))| (k.as_str(), i)).chain(std::iter::once(("default", usize::MAX))).collect();
    let mut found: Vec<(&str, Vec<String>)> = Vec::new();
    for (k, a) in map.iter().take(RUNS_LOOKED_AT) {
        if found.len() == keys {
            break;
        }
        let Value::Str(k) = k else { continue };
        let k = k.as_str();
        if k.len() <= KEY_MOST
            && place.contains_key(k)
            && !found.iter().any(|(f, _)| *f == k)
            && let Some(w) = words_of(a)
        {
            found.push((k, w));
        }
    }
    found.sort_by_key(|(k, _)| place.get(k).copied().unwrap_or(usize::MAX));
    found.into_iter().map(|(k, w)| (k.to_owned(), w)).collect()
}

/// At most this many of an `x-olo-runs` dictionary's entries are looked
/// at, and its keys at most this long (an action's key).
const RUNS_LOOKED_AT: usize = 64;
const KEY_MOST: usize = 64;

/// An `as` within bounds (`RUNS_MOST`: its words, each one's bytes), its
/// shape and sizes looked at where it lies before anything's copied:
/// `x-olo-show`, or an action's in `x-olo-runs`.
fn words_of(v: &zbus::zvariant::Value) -> Option<Vec<String>> {
    use zbus::zvariant::Value;
    let (_, args, bytes) = RUNS_MOST;
    let Value::Array(a) = v else { return None };
    if a.is_empty() || a.len() > args || !a.iter().all(|w| matches!(w, Value::Str(s) if s.len() <= bytes)) {
        return None;
    }
    Some(a.iter().filter_map(|w| if let Value::Str(s) = w { Some(s.as_str().to_owned()) } else { None }).collect())
}

/// `x-olo-show`: [`words_of`].
fn words(v: &OwnedValue) -> Option<Vec<String>> {
    words_of(v)
}

/// A local file's path from a hint: a whole path, or a `file://` URI of
/// this computer's (no host, or `localhost`), its escapes read once.
/// None for anything else: another computer's file isn't the one here
/// of its name, and a name relative to nothing is no file.
pub fn local_path(said: &str) -> Option<String> {
    let path = match said.strip_prefix("file://") {
        None => said.to_owned(),
        Some(rest) => {
            let (host, path) = rest.split_at(rest.find('/')?);
            if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) || path.contains(['?', '#']) {
                return None;
            }
            String::from_utf8(unescape(path)?).ok()?
        }
    };
    (path.starts_with('/') && !path.contains('\0')).then_some(path)
}

/// `%xx` escapes read (once); None if one is cut short or not hex.
fn unescape(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = |c: Option<&u8>| (*c? as char).to_digit(16);
            out.push((hex(b.get(i + 1))? * 16 + hex(b.get(i + 2))?) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// `x-olo-fields`: `a(ss)` in order, or `a{ss}` (sorted by label).
fn fields(v: &OwnedValue) -> Vec<(String, String)> {
    let v = || v.try_clone().ok();
    if let Some(list) = v().and_then(|v| Vec::<(String, String)>::try_from(v).ok()) {
        return list;
    }
    let mut map: Vec<(String, String)> = v().and_then(|v| HashMap::<String, String>::try_from(v).ok()).unwrap_or_default().into_iter().collect();
    map.sort();
    map
}

/// The picture in an image file, no bigger than a card shows it (decoded
/// here, on the bus's thread).
fn picture_file(path: &str) -> Option<Picture> {
    let path = local_path(path)?;
    // (Opened without waiting, and only a file of its own read.)
    let img = crate::pictures::decode(crate::pictures::open_file(&path, None)?)?.thumbnail(PICTURE_MAX, PICTURE_MAX).to_rgba8();
    Some(Picture { width: img.width() as usize, height: img.height() as usize, rgba: img.into_raw() })
}

/// The most a picture keeps, in pixels on a side (a card's 40 points at 2×,
/// with room).
pub const PICTURE_MAX: u32 = 96;

/// `image-data`: (width, height, rowstride, has alpha, bits, channels, data).
fn picture(v: &OwnedValue) -> Option<Picture> {
    use zbus::zvariant::Value;
    // (Looked at where it lies in the message, its sizes first, before any
    // of it is copied: a negative row stride made a huge one, and a short
    // one read rows over each other, a small body made a full picture.)
    let Value::Structure(s) = &**v else { return None };
    let f = s.fields();
    let (Some(Value::I32(w)), Some(Value::I32(h)), Some(Value::I32(stride)), Some(Value::Bool(alpha)), Some(Value::I32(bits)), Some(Value::I32(channels)), Some(Value::Array(data))) =
        (f.first(), f.get(1), f.get(2), f.get(3), f.get(4), f.get(5), f.get(6))
    else {
        return None;
    };
    if *bits != 8 || *w <= 0 || *h <= 0 || *w > 4096 || *h > 4096 || *stride <= 0 || *channels != if *alpha { 4 } else { 3 } {
        return None;
    }
    let (w, h, stride, channels, alpha) = (*w as usize, *h as usize, *stride as usize, *channels as usize, *alpha);
    // (A row at least as long as its pixels; the last row whole; no more
    // bytes than the largest picture's rows take.)
    let row = w.checked_mul(channels)?;
    let need = stride.checked_mul(h - 1)?.checked_add(row)?;
    if stride < row || data.len() < need || data.len() > stride.checked_mul(h)? {
        return None;
    }
    let bytes = data.inner();
    let byte = |i: usize| match bytes.get(i) {
        Some(Value::U8(b)) => Some(*b),
        _ => None,
    };
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let at = y * stride + x * channels;
            rgba.extend_from_slice(&[byte(at)?, byte(at + 1)?, byte(at + 2)?, if alpha { byte(at + 3)? } else { 255 }]);
        }
    }
    Some(Picture { width: w, height: h, rgba })
}

/// Outbound D-Bus signal emitted off the UI thread and outside the model lock
/// in strict FIFO order (preserving `ActivationToken` → `ActionInvoked` →
/// `NotificationClosed` spec order without ever blocking banners or History).
enum BusSignal {
    /// Note `id` closed: the generation of it that closed (`Owners`), if
    /// known (None: whichever is its sender's now).
    Closed(u32, Option<u64>, Reason),
    Action(u32, String),
    ActivationToken(u32, String),
    Replied(u32, String),
}

/// The service, while it runs.
pub struct Bus {
    conn: zbus::blocking::Connection,
    /// Notes that came over org.gtk.Notifications, answered differently.
    gtk: crate::gtk::Shared,
    /// Non-blocking ordered emitter for freedesktop signals.
    signals: std::sync::mpsc::Sender<BusSignal>,
}

/// Where signal `sig` goes: to its note's sender alone. A note nobody
/// owns now is told to nobody (another app hearing "Delete chosen" on a
/// number it also knows acted on its own file), and so is a close of a
/// generation that isn't the note's now, its sender having sent it again
/// since: that one went with the replacing, and lets go of nothing. A
/// close lets go of the note's number here, under the lock it is found
/// under, before its signal goes: a note sent meanwhile to replace it
/// gets a number of its own (`Service::notify_from`). Before, the number
/// was let go of after the signal, and a replacement in between took it
/// again, which the sender, told of the close, then forgot.
fn told_to(owners: &SharedOwners, sig: &BusSignal) -> Option<String> {
    let (id, closes) = match sig {
        BusSignal::Closed(id, generation, _) => (*id, Some(*generation)),
        BusSignal::Action(id, _) | BusSignal::ActivationToken(id, _) | BusSignal::Replied(id, _) => (*id, None),
    };
    let mut owners = owners.lock().unwrap();
    let (to, now) = owners.of(id).map(|(s, g)| (s.to_owned(), g))?;
    if closes.is_some_and(|generation| generation.is_some_and(|g| g != now)) {
        return None;
    }
    if closes.is_some() {
        owners.retire(id, now);
    }
    Some(to)
}

impl Bus {
    pub fn connection(&self) -> zbus::blocking::Connection {
        self.conn.clone()
    }

    /// Serve notifications on the session bus (or `address`, for tests).
    /// Fails if another notification service has the name.
    /// On upgrade, restore live senders before accepting new requests.
    pub fn serve(
        address: Option<&str>,
        next: std::sync::Arc<AtomicU32>,
        (snapshot, archived): (std::sync::Arc<olo_sync::Mutex<String>>, std::sync::Arc<olo_sync::Mutex<String>>),
        handoff: &Handoff,
        slot: &std::sync::Arc<olo_sync::Mutex<Option<Bus>>>,
        prepare: impl Fn(&Note) + Send + Sync + 'static,
        to_ui: impl Fn(In) + Send + Sync + 'static,
    ) -> zbus::Result<()> {
        let builder = match address {
            Some(a) => zbus::blocking::connection::Builder::address(a)?,
            None => zbus::blocking::connection::Builder::session()?,
        };
        // A client can call as soon as the bus grants the name. Queue
        // restored ownership on the app looper before its first call.
        let ready = std::sync::Arc::new(std::sync::OnceLock::new());
        let deliver = std::sync::Arc::new(to_ui);
        let (gate, post) = (ready.clone(), deliver.clone());
        let to_ui: std::sync::Arc<dyn Fn(In) + Send + Sync> = std::sync::Arc::new(move |event| {
            if *gate.wait() {
                post(event);
            }
        });
        let prepare = std::sync::Arc::new(prepare);
        let ui = to_ui.clone();
        let senders: Senders = Default::default();
        let owners: SharedOwners = Default::default();
        let deskbars: Deskbars = Default::default();
        let service = Service {
            next: next.clone(),
            senders: senders.clone(),
            owners: owners.clone(),
            tags: Default::default(),
            prepare: prepare.clone(),
            to_ui: Box::new(move |m| ui(m)),
            address: address.map(str::to_owned),
            checks: Default::default(),
            deskbars: deskbars.clone(),
        };
        let gtk: crate::gtk::Shared = Default::default();
        let ui = to_ui.clone();
        let gtk_service = crate::gtk::Service {
            next: next.clone(),
            registry: gtk.clone(),
            to_ui: Box::new(move |m| {
                if let In::Show(note) = &m {
                    prepare(note);
                }
                ui(m)
            }),
        };
        let requests = Requests::default();
        let service = Standard { requests: requests.clone(), service: std::sync::Arc::new(service) };
        let gtk_service = crate::gtk::Interface { requests, service: std::sync::Arc::new(gtk_service) };
        let to_ui_gone = to_ui.clone();
        let mut controls = Controls::new(snapshot, archived, to_ui);
        controls.senders = senders.clone();
        let conn = builder.method_timeout(CALL_TIMEOUT).serve_at(PATH, service)?.serve_at(crate::gtk::PATH, gtk_service)?.serve_at(CONTROL_PATH, controls)?.build()?;
        if conn.server_guid() == handoff.bus {
            next.fetch_max(handoff.next, Ordering::Relaxed);
        }
        // Neither public name should appear until both workers are ready.
        let register = || -> zbus::Result<_> {
            let claims = follow_senders(&conn, senders, deskbars, owners.clone(), to_ui_gone, handoff)?;
            let (signals, rx) = std::sync::mpsc::channel::<BusSignal>();
            let sig_conn = conn.clone();
            let sig_owners = owners.clone();
            std::thread::Builder::new()
                .name("notes-signals".into())
                .spawn(move || {
                    for sig in rx {
                        let Some(to) = told_to(&sig_owners, &sig) else { continue };
                        let to = Some(to.as_str());
                        let _ = match sig {
                            BusSignal::Closed(id, _, reason) => sig_conn.emit_signal(to, PATH, NAME, "NotificationClosed", &(id, reason as u32)),
                            BusSignal::Action(id, key) => sig_conn.emit_signal(to, PATH, NAME, "ActionInvoked", &(id, key)),
                            BusSignal::ActivationToken(id, token) => sig_conn.emit_signal(to, PATH, NAME, "ActivationToken", &(id, token)),
                            BusSignal::Replied(id, text) => sig_conn.emit_signal(to, PATH, NAME, "NotificationReplied", &(id, text)),
                        };
                    }
                })
                .map_err(|e| zbus::Error::Failure(format!("no thread to send notification signals: {e}")))?;
            // (The builder's `name` counts "someone else has it" as success.)
            let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
            match conn.request_name_with_flags(NAME, flags)? {
                zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner => {}
                _ => return Err(zbus::Error::NameTaken),
            }
            // GLib's interface too, so GApplication apps use it (their actions
            // then reach the app even after it quit). Not ours if a GNOME Shell
            // has it.
            if let Err(e) = conn.request_name_with_flags(crate::gtk::NAME, flags) {
                tracing::info!("notifications: no {}: {e}", crate::gtk::NAME);
            }
            Ok((signals, claims))
        };
        match register() {
            Ok((signals, claims)) => {
                *slot.lock().unwrap() = Some(Bus { conn, gtk, signals });
                if !claims.is_empty() {
                    deliver(In::Reconnected(claims));
                }
                let _ = ready.set(true);
                Ok(())
            }
            Err(error) => {
                let _ = ready.set(false);
                // A subscription owns a connection too. Close it on a
                // failed attempt before the next one subscribes.
                let _ = conn.close();
                Err(error)
            }
        }
    }

    /// Note `id` closed (`generation`: the generation of it that closed, from its
    /// `Note::generation`, if known).
    pub fn closed(&self, id: u32, generation: Option<u64>, reason: Reason) {
        let mut gtk = self.gtk.lock().unwrap();
        if gtk.contains(id) {
            // GLib's interface has no such signal.
            gtk.forget(id);
            return;
        }
        let _ = self.signals.send(BusSignal::Closed(id, generation, reason));
    }

    /// Whether note `id` came over GLib's interface and is still live
    /// there (its actions reach its app by its id, `gtk::activate`,
    /// whatever its connection: there's none to follow).
    pub fn has_gtk(&self, id: u32) -> bool {
        self.gtk.lock().unwrap().contains(id)
    }

    pub fn action(&self, id: u32, key: &str) {
        if let Some((app, action, token)) = self.gtk.lock().unwrap().resolve(id, key) {
            crate::gtk::activate(self.conn.clone(), app, action, token);
            return;
        }
        let _ = self.signals.send(BusSignal::Action(id, key.to_owned()));
    }

    /// Sent just before an action, so the app may bring its window forward.
    pub fn activation_token(&self, id: u32, token: &str) {
        let mut gtk = self.gtk.lock().unwrap();
        if gtk.contains(id) {
            gtk.set_token(id, token);
            return;
        }
        let _ = self.signals.send(BusSignal::ActivationToken(id, token.to_owned()));
    }

    /// The answer typed into an inline reply.
    pub fn replied(&self, id: u32, text: &str) {
        let _ = self.signals.send(BusSignal::Replied(id, text.to_owned()));
    }
}

/// The connections that have sent notifications, by unique name, and
/// whether the bus has said each is there (`Service::notify_from`).
type Senders = std::sync::Arc<olo_sync::Mutex<HashMap<String, bool>>>;

/// Whether each sender is Deskbar (`Service::deskbar`), by unique name.
type Deskbars = std::sync::Arc<olo_sync::Mutex<HashMap<String, bool>>>;

/// Tell the UI of each connection that leaves the bus having sent
/// notifications (asleep between them; any other leaving is passed over
/// here): what it sent stops being open at its app.
fn follow_senders(
    conn: &zbus::blocking::Connection,
    senders: Senders,
    deskbars: Deskbars,
    owners: SharedOwners,
    to_ui: std::sync::Arc<dyn Fn(In) + Send + Sync>,
    handoff: &Handoff,
) -> zbus::Result<Vec<Claim>> {
    let dbus = zbus::blocking::fdo::DBusProxy::new(conn)?;
    // (Only names left without an owner: a connection gone.)
    let changes = dbus.receive_name_owner_changed_with_args(&[(2, "")])?;
    // Subscribe before taking the snapshot so a departure cannot fall
    // between the two. A fresh bus can reuse a previous bus's names.
    let mut claims = Vec::new();
    if conn.server_guid() == handoff.bus && !handoff.notes.is_empty() {
        let live = dbus.list_names()?;
        let mut tracked = senders.lock().unwrap();
        let mut owners = owners.lock().unwrap();
        for (&id, (uid, sender)) in &handoff.notes {
            if !sender.starts_with(':') || !live.iter().any(|n| n.as_str() == sender) {
                continue;
            }
            tracked.insert(sender.clone(), true);
            let generation = owners.claim(id, Some(sender.clone()));
            claims.push(Claim { id, uid: *uid, sender: sender.clone(), generation });
        }
    }
    let followed = std::thread::Builder::new().name("notes-senders".into()).spawn(move || {
        for c in changes {
            let Ok(args) = c.args() else { continue };
            if args.new_owner().is_some() || !args.name().starts_with(':') {
                continue;
            }
            // (Under the senders' lock, as `Service::deskbar` keeps its
            // answers and `Service::notify` tells of a note.)
            let mut senders = senders.lock().unwrap();
            deskbars.lock().unwrap().remove(args.name().as_str());
            if senders.remove(args.name().as_str()).is_some() {
                // (Its notes are nobody's now: a later connection given its
                // number, or one naming theirs, takes none of them over.)
                owners.lock().unwrap().gone(args.name().as_str());
                to_ui(In::SenderGone(args.name().to_string()));
            }
        }
    });
    followed.map_err(|e| zbus::Error::Failure(format!("no thread to follow senders: {e}")))?;
    Ok(claims)
}

/// Bound calls to the notification service and to tray apps.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The command line's side: a call to the running service on a connection.
pub fn call_on(conn: &zbus::blocking::Connection, destination: Option<&str>, method: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> zbus::Result<zbus::Message> {
    conn.call_method(destination, CONTROL_PATH, Some(CONTROL), method, body)
}

/// The command line's side: a call to the running service.
pub fn call(address: Option<&str>, method: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> zbus::Result<zbus::Message> {
    let builder = match address {
        Some(a) => zbus::blocking::connection::Builder::address(a)?,
        None => zbus::blocking::connection::Builder::session()?,
    };
    let conn = builder.method_timeout(CALL_TIMEOUT).build()?;
    call_on(&conn, Some(NAME), method, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_bus() -> (tempfile::TempDir, String) {
        let dir = crate::test_dir::with_limit("notes-bus-", 103);
        let address = format!("unix:path={}/bus", dir.path().display());
        let mut broker = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
        // The private child has the lifetime of this bus.
        std::thread::spawn(move || zbus::block_on(broker.run()).unwrap());
        (dir, address)
    }

    fn start_service(n: &mut crate::Notifications, address: &str, state: Option<&str>) -> std::sync::mpsc::Receiver<In> {
        let (post, incoming) = std::sync::mpsc::channel();
        let handoff = n.handoff(state.map(|s| serde_json::from_str(s).unwrap()).as_ref());
        Bus::serve(
            Some(address),
            n.next_id.clone(),
            (n.snapshot.clone(), n.archived_snapshot.clone()),
            &handoff,
            &n.bus,
            |_| {},
            move |event| {
                let _ = post.send(event);
            },
        )
        .unwrap();
        for event in incoming.try_iter() {
            n.message(crate::Msg::In(event));
        }
        incoming
    }

    #[test]
    fn a_slow_banner_does_not_hold_another_senders_disconnect_or_note() {
        slow_banner(false);
    }

    #[test]
    fn a_slow_banner_from_gtk_leaves_the_other_senders_free() {
        slow_banner(true);
    }

    fn slow_banner(from_gtk: bool) {
        use crate::gtk;
        use std::sync::mpsc;
        use zbus::blocking::{Connection, connection::Builder};

        crate::tests::with_banners(|n| {
            let (_dir, address) = private_bus();
            let (started, reading) = mpsc::channel();
            let (resume, wait) = mpsc::channel();
            let wait = std::sync::Mutex::new(wait);
            let (post, events) = mpsc::channel();
            let prepare = move |note: &Note| {
                if note.app_name == "Archive" {
                    started.send(()).unwrap();
                    wait.lock().unwrap().recv_timeout(CALL_TIMEOUT).unwrap();
                }
            };
            Bus::serve(Some(&address), n.next_id.clone(), (n.snapshot.clone(), n.archived_snapshot.clone()), &Handoff::default(), &n.bus, prepare, move |event| {
                let _ = post.send(event);
            })
            .unwrap();
            let connect = || Builder::address(address.as_str()).unwrap().method_timeout(CALL_TIMEOUT).build().unwrap();
            let notify = |app: &Connection, name: &str, gtk: bool| {
                let hints = HashMap::<String, OwnedValue>::new();
                if gtk {
                    let body = (format!("org.olo.tests.{name}"), "first", hints);
                    app.call_method(Some(gtk::NAME), gtk::PATH, Some(gtk::NAME), "AddNotification", &body).unwrap();
                } else {
                    let body = (name, 0u32, "", "Ready", "", Vec::<String>::new(), hints, 0i32);
                    app.call_method(Some(NAME), PATH, Some(NAME), "Notify", &body).unwrap();
                }
            };
            let (leaving, archive, mail) = (connect(), connect(), connect());
            let sender = leaving.unique_name().unwrap().to_string();
            notify(&leaving, "Files", false);
            assert!(matches!(events.recv_timeout(CALL_TIMEOUT).unwrap(), In::Show(note) if note.app_name == "Files"));
            notify(&archive, "Earlier", false);
            let In::Show(earlier) = events.recv_timeout(CALL_TIMEOUT).unwrap() else { panic!("missing earlier note") };
            std::thread::scope(|scope| {
                scope.spawn(|| notify(&archive, "Archive", from_gtk));
                reading.recv_timeout(CALL_TIMEOUT).unwrap();
                // The close from this same connection must follow the
                // delayed call, even when it used the GTK interface.
                let close = zbus::Message::method_call(PATH, "CloseNotification").unwrap().destination(NAME).unwrap().interface(NAME).unwrap().build(&(earlier.id,)).unwrap();
                archive.send(&close).unwrap();
                leaving.close().unwrap();
                scope.spawn(|| notify(&mail, "Mail", false));
                let (mut gone, mut shown) = (false, false);
                for _ in 0..2 {
                    match events.recv_timeout(Duration::from_secs(3)) {
                        Ok(In::SenderGone(s)) if s == sender => gone = true,
                        Ok(In::Show(note)) if note.app_name == "Mail" => shown = true,
                        _ => break,
                    }
                }
                resume.send(()).unwrap();
                assert!(gone && shown, "while Archive waited, Files disconnected: {gone}, Mail delivered: {shown}");
            });
            assert!(matches!(events.recv_timeout(CALL_TIMEOUT).unwrap(), In::Show(note) if note.app_name == "Archive"));
            assert!(matches!(events.recv_timeout(CALL_TIMEOUT).unwrap(), In::Close(id) if id == earlier.id));
        });
    }

    #[test]
    fn a_share_needs_published_status_and_waits_for_earlier_banners() {
        crate::tests::with_banners(|n| {
            let (_dir, address) = private_bus();
            let events = start_service(n, &address, None);
            let ask = |n: &mut crate::Notifications| {
                let client = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().method_timeout(CALL_TIMEOUT).build().unwrap();
                let request = std::thread::spawn(move || call_on(&client, Some(NAME), "BeforeSharing", &()));
                n.message(crate::Msg::In(events.recv_timeout(CALL_TIMEOUT).unwrap()));
                request.join().unwrap()
            };
            let note = |id| crate::Entry { id, app: "Mail".into(), summary: format!("Message {id}"), unread: true, live: true, shown: true, ..Default::default() }.to_note(None);
            n.show(note(1));
            assert!(ask(n).is_err(), "a bus call alone claimed a share");
            assert_eq!(n.cards.len(), 1);
            n.screen.lock().unwrap().shared = true;
            ask(n).unwrap();
            n.show(note(2));
            assert!(n.cards.is_empty());
            assert_eq!(n.history.unread(), 2);
        });
    }

    #[test]
    fn capture_hides_only_its_app_until_the_last_frame_or_timeout() {
        use crate::{CAPTURE_MOST, Entry, HOLD, Msg, Notifications};
        use std::time::Instant;
        crate::tests::with_banners(|n| {
            let (_dir, address) = private_bus();
            let events = start_service(n, &address, None);
            let receive = |n: &mut Notifications| n.message(Msg::In(events.recv_timeout(CALL_TIMEOUT).unwrap()));
            let begin = |n: &mut Notifications, method: &'static str| {
                let client = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().method_timeout(CALL_TIMEOUT).build().unwrap();
                let request = std::thread::spawn(move || {
                    call_on(&client, Some(NAME), method, &("olo-screenshot",)).unwrap();
                    client
                });
                receive(n);
                request.join().unwrap()
            };
            let note = |id, app: &str| Entry { id, desktop_entry: Some(app.into()), app: app.into(), unread: true, live: true, shown: true, ..Default::default() }.to_note(None);
            let first = begin(n, "BeginCapture");
            let second = begin(n, "BeginCapture");
            n.show(note(1, "olo-screenshot"));
            n.show(note(2, "olo-mail"));
            n.release_held(Instant::now() + HOLD);
            assert_eq!(n.cards.iter().map(|c| c.note.id).collect::<Vec<_>>(), [2]);
            first.close().unwrap();
            receive(n);
            assert_eq!(n.cards.len(), 1);
            second.close().unwrap();
            receive(n);
            assert_eq!(n.cards.len(), 2);

            let _stalled = begin(n, "BeginCapture");
            n.show(note(3, "olo-screenshot"));
            n.release_held(Instant::now() + CAPTURE_MOST);
            assert!(n.cards.iter().any(|c| c.note.id == 3));
            let legacy = begin(n, "PutAway");
            legacy.close().unwrap();
            n.show(note(4, "olo-screenshot"));
            assert_eq!(n.cards.iter().map(|c| c.note.id).collect::<Vec<_>>(), [2]);
            n.release_held(Instant::now() + crate::AWAY_MOST + HOLD);
            assert!(n.cards.iter().any(|c| c.note.id == 4));
        });
    }

    #[test]
    fn a_banner_menu_action_keeps_its_note_and_key_in_the_tree() {
        use olo_kit::lint::{Lint, drawn};

        crate::tests::with_banners(|_| {
            let _program = Lint::new();
            let (_dir, address) = private_bus();
            let mut n = crate::Notifications::load(olo_kit::Proxy::new(|_| {}));
            let events = start_service(&mut n, &address, None);
            let owner = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().method_timeout(CALL_TIMEOUT).build().unwrap();
            let proxy = zbus::blocking::Proxy::new(&owner, NAME, PATH, NAME).unwrap();
            let hints = HashMap::from([("suppress-sound", OwnedValue::from(true))]);
            let mut actions: Vec<_> = (1..=9).flat_map(|i| [format!("sheet:{i}"), format!("Go to sheet {i}")]).collect();
            actions.extend(["inline-reply".into(), "Reply".into()]);
            let id: u32 = proxy.call("Notify", &("Sketch", 0u32, "", "Drawing", "", actions, hints, 0i32)).unwrap();
            n.message(crate::Msg::In(events.recv_timeout(CALL_TIMEOUT).unwrap()));
            let shared = std::sync::Arc::new(olo_sync::Mutex::new(n));
            let model = shared.clone();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Banner", crate::WIDTH, 280.), move |cx| crate::banners::Banners::new(model, cx));
            let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
            let reply = nodes.iter().find(|node| node.name.as_deref() == Some("Reply")).expect("reply field");
            let send = nodes.iter().find(|node| node.name.as_deref() == Some("Send")).expect("Send button");
            assert!(reply.width > send.width && reply.y + reply.height <= send.y, "Reply {reply:?}, Send {send:?}");
            let last = nodes.iter().find(|node| node.name.as_deref() == Some("Go to sheet 9")).expect("the tree lost a menu action");
            assert!(last.role == "MenuItem" && !last.clickable);
            let value: serde_json::Value = serde_json::from_str(last.value.as_deref().unwrap()).unwrap();
            window.close();
            let mut invoked = proxy.receive_signal("ActionInvoked").unwrap();
            let (send, action) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let signal = invoked.next().unwrap();
                let _ = send.send(signal.body().deserialize::<(u32, String)>().unwrap());
            });
            shared.lock().unwrap().control(Control::Invoke(value["id"].as_u64().unwrap() as u32, value["action"].as_str().unwrap().into()));
            assert_eq!(action.recv_timeout(CALL_TIMEOUT).unwrap(), (id, "sheet:9".to_owned()));
        });
    }

    #[test]
    fn only_the_live_sender_can_replace_or_close_a_note_after_an_upgrade() {
        use crate::{Msg, Notifications};
        use std::sync::mpsc;
        use zbus::blocking::{Connection, connection::Builder};

        crate::tests::with_banners(|before| {
            let (_dir, address) = private_bus();
            let connect = || Builder::address(address.as_str()).unwrap().method_timeout(CALL_TIMEOUT).build().unwrap();
            let owner = connect();
            let stranger = connect();
            let notify = |app: &Connection, replaces: u32| {
                let hints = HashMap::from([("suppress-sound", OwnedValue::from(true))]);
                let body = ("Sketch", replaces, "", "An unsaved drawing", "", vec!["show", "Show"], hints, 0i32);
                app.call_method(Some(NAME), PATH, Some(NAME), "Notify", &body).unwrap().body().deserialize::<u32>().unwrap()
            };
            let close = |app: &Connection, id: u32| {
                app.call_method(Some(NAME), PATH, Some(NAME), "CloseNotification", &(id,)).unwrap();
            };
            let start = |n: &mut Notifications, state: Option<&str>| start_service(n, &address, state);
            let stop = |n: &mut Notifications| {
                let bus = n.bus.lock().unwrap().take().unwrap();
                bus.conn.release_name(NAME).unwrap();
                bus.conn.close().unwrap();
            };
            let events = start(before, None);
            let id = notify(&owner, 0);
            before.message(Msg::In(events.recv_timeout(CALL_TIMEOUT).unwrap()));
            crate::store::flush_writes();
            let state = before.upgrade_state();
            stop(before);
            for problem in ["other bus", "different entry", "sender gone"] {
                let mut bad: serde_json::Value = serde_json::from_str(state.as_deref().unwrap()).unwrap();
                let key = id.to_string();
                match problem {
                    "other bus" => bad["owners"]["bus"] = serde_json::json!("a different bus"),
                    "different entry" => bad["owners"]["notes"][&key][0] = serde_json::json!(u64::MAX),
                    _ => bad["owners"]["notes"][&key][1] = serde_json::json!(":999.1000"),
                }
                let mut stale = Notifications::load(olo_kit::Proxy::new(|_| {}));
                let events = start(&mut stale, Some(&bad.to_string()));
                assert!(!stale.open_at_app(id), "{problem}");
                close(&owner, id);
                assert_ne!(notify(&owner, id), id, "{problem}");
                assert!(matches!(events.recv_timeout(CALL_TIMEOUT).unwrap(), In::Show(note) if note.id != id));
                stop(&mut stale);
            }
            let mut after = Notifications::load(olo_kit::Proxy::new(|_| {}));
            after.restore_banners();
            let events = start(&mut after, state.as_deref());
            assert!(after.open_at_app(id), "the upgrade lost the sender");
            assert!(after.history.newest(id).unwrap().actions_now().iter().any(|(key, _)| key == "show"));
            let service = zbus::blocking::Proxy::new(&owner, NAME, PATH, NAME).unwrap();
            let mut actions = service.receive_signal("ActionInvoked").unwrap();
            let (send, received) = mpsc::channel();
            std::thread::spawn(move || {
                let signal = actions.next().unwrap();
                let _ = send.send(signal.body().deserialize::<(u32, String)>().unwrap());
            });
            after.bus(|b| b.action(id, "show"));
            assert_eq!(received.recv_timeout(CALL_TIMEOUT).unwrap(), (id, "show".to_owned()));
            close(&stranger, id);
            assert_ne!(notify(&stranger, id), id);
            assert!(matches!(events.recv_timeout(CALL_TIMEOUT).unwrap(), In::Show(note) if note.id != id));
            assert_eq!(notify(&owner, id), id);
            assert!(matches!(events.recv_timeout(CALL_TIMEOUT).unwrap(), In::Show(note) if note.id == id));
            close(&owner, id);
            assert!(matches!(events.recv_timeout(CALL_TIMEOUT).unwrap(), In::Close(note) if note == id));
            stop(&mut after);
        });
    }

    #[test]
    fn waiting_rows_open_the_senders_tray_and_only_a_success_puts_the_clicked_card_off() {
        use crate::{Msg, Notifications};
        use olo_protocol::notifications::{Attention, BadgeOwner, WaitingTray, Waits};
        use std::{os::unix::net::UnixStream, sync::mpsc};
        use zbus::blocking::{Connection, connection::Builder};

        crate::tests::with_banners(|n| {
            let (a, b) = UnixStream::pair().unwrap();
            let client = std::thread::spawn(move || Builder::async_io_unix_stream(a).p2p().method_timeout(CALL_TIMEOUT).build().unwrap());
            let messages = Builder::async_io_unix_stream(b).server(zbus::Guid::generate()).unwrap().p2p().build_message_iterator().unwrap();
            let peer = Connection::from(&messages);
            let (post, calls) = mpsc::channel();
            std::thread::spawn(move || {
                for m in messages.flatten() {
                    if post.send(m).is_err() {
                        break;
                    }
                }
            });
            let conn = client.join().unwrap();
            let owner = BadgeOwner { bus: conn.server_guid().to_owned(), sender: ":1.5".into() };
            *n.bus.lock().unwrap() = Some(Bus { conn, gtk: Default::default(), signals: mpsc::channel().0 });
            let (send, results) = mpsc::channel();
            n.proxy = olo_kit::Proxy::new(move |msg| {
                if let Ok(msg) = msg.downcast::<Msg>()
                    && matches!(*msg, Msg::WaitingResult { .. })
                {
                    let _ = send.send(*msg);
                }
            });
            let receive = |n: &mut Notifications| n.message(results.recv_timeout(CALL_TIMEOUT).expect("waiting for a click result"));
            let click = |n: &mut Notifications, id| {
                n.control(Control::Invoke(id, "default".into()));
                let call = calls.recv_timeout(CALL_TIMEOUT).expect("tray activation");
                let h = call.header();
                assert_eq!(h.destination().unwrap().as_str(), ":1.5");
                assert_eq!(h.path().unwrap().as_str(), "/notes/tray");
                assert_eq!(h.interface().unwrap().as_str(), "org.kde.StatusNotifierItem");
                assert_eq!(h.member().unwrap().as_str(), "Activate");
                assert_eq!(call.body().deserialize::<(i32, i32)>().unwrap(), (415, 72));
                assert!(n.waiting.cards(|_| vec![]).iter().any(|c| c.id == id), "put off before the app answered");
                call
            };
            let accept = |call: zbus::Message| {
                peer.send(&zbus::Message::method_return(&call.header()).unwrap().sender(":1.5").unwrap().build(&()).unwrap()).unwrap();
            };
            let mut badge = Attention {
                app: "org.example.Notes".into(),
                count: 4,
                waits: ["One", "Two", "Three", "Three"].map(|s| Waits { what: s.into(), ..Default::default() }).to_vec(),
                owner: Some(owner),
                tray: Some(WaitingTray { path: "/notes/tray".into(), at: (415, 72) }),
                ..Default::default()
            };
            n.message(Msg::Attention(vec![badge.clone()]));
            let cards = n.waiting.cards(|_| vec![]);
            let id = cards[1].id;
            let refused = click(n, id);
            peer.reply_error(&refused.header(), "org.freedesktop.DBus.Error.Failed", &"Busy").unwrap();
            receive(n);
            assert_eq!(n.waiting.cards(|_| vec![]), cards);

            let call = click(n, id);
            // An update can arrive before the app answers. The clicked
            // row is still there, alongside two identical siblings.
            badge.waits[0].what = "New".into();
            n.message(Msg::Attention(vec![badge.clone()]));
            accept(call);
            receive(n);
            let left = n.waiting.cards(|_| vec![]);
            assert_eq!(left.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["New", "Three", "Three"]);
            assert_ne!(left[1].id, left[2].id);

            badge.waits.clear();
            n.message(Msg::Attention(vec![badge.clone()]));
            let count = n.waiting.apps[0].id;
            let call = click(n, count);
            badge.count += 1;
            n.message(Msg::Attention(vec![badge.clone()]));
            accept(call);
            receive(n);
            assert!(!n.waiting.apps[0].put_off(), "a late reply hid a new count");
            accept(click(n, count));
            receive(n);
            assert!(n.waiting.apps[0].put_off());

            badge.owner.as_mut().unwrap().bus = zbus::Guid::generate().to_string();
            n.message(Msg::Attention(vec![badge]));
            assert!(!n.waiting.apps[0].put_off(), "a new sender inherited Later");
            n.open_waiting(n.waiting.apps[0].id);
            receive(n);
            assert!(calls.try_recv().is_err(), "sent to a name from another bus");
            assert!(!n.waiting.apps[0].put_off());
        });
    }

    fn s(v: &str) -> OwnedValue {
        OwnedValue::try_from(zbus::zvariant::Value::from(v)).unwrap()
    }

    #[test]
    fn hints_and_timeouts() {
        let mut hints = HashMap::new();
        let n = note(3, false, "App".into(), "".into(), "Hi".into(), "There".into(), vec!["default".into(), "Open".into(), "later".into(), "Later".into()], &hints, -1);
        assert_eq!(n.timeout, Some(DEFAULT_TIMEOUT));
        assert_eq!(n.actions, [("default".to_owned(), "Open".to_owned()), ("later".to_owned(), "Later".to_owned())]);
        assert!(n.kind == Kind::Information && n.icon.is_none() && n.sound == Some(Sound::Default));
        assert_eq!(note(3, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, 0).timeout, None);
        assert_eq!(note(3, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, 1500).timeout, Some(Duration::from_millis(1500)));
        hints.insert("urgency".to_owned(), OwnedValue::from(2u8));
        // Critical urgency: urgent (it stays), and no error for that.
        let n = note(3, false, "".into(), "file:///tmp/x.png".into(), "".into(), "".into(), vec![], &hints, 1500);
        assert!(n.kind == Kind::Important && n.urgent && n.timeout.is_none());
        assert_eq!(n.icon.as_deref(), Some("/tmp/x.png"));
        // An error is one its sender says is one: Olo's own hint (with
        // or without urgency), or the spec's ".error" categories; a call
        // that's critical is urgent and important, never an error.
        let with = |pairs: &[(&str, OwnedValue)], timeout: i32| {
            let hints: HashMap<String, OwnedValue> = pairs.iter().map(|(k, v)| ((*k).to_owned(), v.try_clone().unwrap())).collect();
            let n = note(3, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, timeout);
            (n.kind, n.urgent, n.timeout.is_none())
        };
        let text = |s: &str| OwnedValue::try_from(zbus::zvariant::Value::from(s)).unwrap();
        assert!(with(&[("x-olo-type", text("error")), ("urgency", OwnedValue::from(2u8))], -1) == (Kind::Error, true, true));
        assert!(with(&[("x-olo-type", text("error"))], -1) == (Kind::Error, false, true));
        assert!(with(&[("category", text("transfer.error"))], -1) == (Kind::Error, false, true));
        assert!(with(&[("category", text("call.incoming")), ("urgency", OwnedValue::from(2u8))], -1) == (Kind::Important, true, true));
        assert!(with(&[("category", text("call.incoming"))], -1) == (Kind::Important, false, false));
        assert!(with(&[("urgency", OwnedValue::from(0u8))], -1) == (Kind::Information, false, false));
    }

    /// A note without a close box (`x-olo-no-close`: the session's notice
    /// while Log Out waits) is one that goes with its sender: without
    /// `transient` the hint is ignored, so no program can leave a banner
    /// up that nobody can close.
    #[test]
    fn no_close_box_only_on_a_note_that_goes_with_its_sender() {
        let flag = |pairs: &[&str]| {
            let hints: HashMap<String, OwnedValue> = pairs.iter().map(|k| ((*k).to_owned(), OwnedValue::from(true))).collect();
            note(9, false, "Olo".into(), "".into(), "Logging Out".into(), "".into(), vec![], &hints, 0).no_close
        };
        assert!(flag(&[hint::NO_CLOSE, "transient"]));
        assert!(!flag(&[hint::NO_CLOSE]), "a note kept in the history had no close box");
        assert!(!flag(&["transient"]));
    }

    #[test]
    fn cue_only_accepts_theme_names_and_never_posts_a_card() {
        let (tx, rx) = std::sync::mpsc::channel();
        let service = Controls::new(Default::default(), Default::default(), std::sync::Arc::new(move |msg| tx.send(msg).unwrap()));
        let play = |name: &str, volume| service.play_cue("Rex".into(), name.into(), volume);
        assert!(play("../file", 40).is_err());
        assert!(play("bell", 101).is_err());
        play("bell", 0).unwrap();
        assert!(rx.try_recv().is_err());
        play("message-new-instant", 45).unwrap();
        assert!(matches!(rx.try_recv(), Ok(In::Cue(app, Sound::NamedAt(name, 45))) if app == "Rex" && name == "message-new-instant"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn progress_reply_sound_and_kinds() {
        let mut hints = HashMap::new();
        hints.insert("value".to_owned(), OwnedValue::from(42i32));
        let n = note(1, false, "Files".into(), "".into(), "Copying".into(), "".into(), vec![], &hints, -1);
        assert_eq!((n.kind, n.progress, n.sound), (Kind::Progress, Some(0.42), None));
        let mut hints = HashMap::new();
        hints.insert("category".to_owned(), s("im.received"));
        hints.insert("sound-name".to_owned(), s("message-new-instant"));
        hints.insert("x-kde-reply-placeholder-text".to_owned(), s("Answer Ann"));
        let n = note(2, false, "Chat".into(), "".into(), "Ann".into(), "<b>hey</b> you".into(), vec!["inline-reply".into(), "".into()], &hints, -1);
        assert_eq!(n.kind, Kind::Important);
        assert_eq!(n.sound, Some(Sound::Name("message-new-instant".into())));
        for (volume, expected) in [(0u8, None), (35, Some(Sound::NamedAt("message-new-instant".into(), 35))), (255, Some(Sound::Name("message-new-instant".into())))] {
            hints.insert(hint::SOUND_VOLUME.into(), OwnedValue::from(volume));
            let quiet = note(3, false, "Chat".into(), "".into(), "Ann".into(), "".into(), vec![], &hints, -1);
            assert_eq!(quiet.sound, expected);
        }
        // (It goes in its time, as any other: it stays while answered.)
        assert_eq!((n.reply.as_deref(), n.actions.len(), n.timeout), (Some("Answer Ann"), 0, Some(DEFAULT_TIMEOUT)));
        assert_eq!(markup::plain(&n.body), "hey you");
        hints.insert("suppress-sound".to_owned(), OwnedValue::from(true));
        hints.insert("transient".to_owned(), OwnedValue::from(true));
        let n = note(2, false, "Chat".into(), "".into(), "Ann".into(), "".into(), vec![], &hints, -1);
        assert!(n.sound.is_none() && n.transient);
        // What shows the thing a note is about (`x-olo-show`): kept with
        // it, through the history's file too; none unless said.
        assert!(n.show.is_empty());
        hints.insert("x-olo-show".to_owned(), OwnedValue::try_from(zbus::zvariant::Value::from(vec!["--show-shell".to_owned(), "17".to_owned()])).unwrap());
        hints.insert("desktop-entry".to_owned(), s("olo-terminal"));
        let n = note(5, false, "Terminal".into(), "".into(), "Claude Code needs your answer".into(), "".into(), vec!["default".into(), "Show".into()], &hints, -1);
        assert_eq!(n.show, ["--show-shell", "17"]);
        let kept: crate::store::Entry = serde_json::from_str(&serde_json::to_string(&crate::store::Entry::from_note(&n, true)).unwrap()).unwrap();
        assert_eq!((kept.show.as_slice(), kept.desktop_entry.as_deref()), (&["--show-shell".to_owned(), "17".to_owned()][..], Some("olo-terminal")));
        // Only Olo's own programs are ever started for it, by their
        // desktop entry; anything else's click brings its app forward.
        assert_eq!(crate::own_program(Some("olo-terminal")), Some("olo-terminal"));
        assert_eq!(crate::own_program(Some("olo-terminal.desktop")), Some("olo-terminal"));
        assert_eq!(crate::own_program(Some("org.gnome.Calendar")), None);
        assert_eq!(crate::own_program(Some("../../bin/sh")), None);
        assert_eq!(crate::own_program(None), None);
        assert!(!crate::show_what(Some("org.gnome.Calendar"), &["--version".to_owned()]));
        assert!(!crate::show_what(Some("olo-terminal"), &[]));
    }

    #[test]
    fn a_recording_with_a_custom_name_drags_only_with_its_receipt_and_media() {
        let dir = crate::test_dir::new("notes-recording-");
        let movie = dir.path().join("demo.custom");
        let path = movie.to_str().unwrap();
        let poster = dir.path().join("poster.png");
        let pixels = image::RgbaImage::from_pixel(8, 5, image::Rgba([1, 2, 3, 255]));
        pixels.save(&poster).unwrap();
        pixels.save_with_format(&movie, image::ImageFormat::Gif).unwrap();
        let saved = |id: FileId, receipt: bool| {
            let mut hints = HashMap::from([
                ("desktop-entry".to_owned(), s("olo-screenshot")),
                (hint::FILE.to_owned(), s(path)),
                (hint::IMAGE.to_owned(), s(poster.to_str().unwrap())),
                (hint::LENGTH.to_owned(), OwnedValue::from(4u32)),
                (hint::SHOW.to_owned(), OwnedValue::try_from(zbus::zvariant::Value::from(vec!["--saved".to_string(), "open".into(), path.into(), id.to_string()])).unwrap()),
            ]);
            if receipt {
                hints.insert(hint::FILE_ID.into(), s(&id.to_string()));
            }
            note(9, false, "Screenshot".into(), "".into(), "".into(), "".into(), vec!["default".into(), "Open".into()], &hints, -1).look
        };
        let id = FileId::of(&movie).unwrap();
        assert_eq!(saved(id, false).dragged(), None);
        let look = saved(id, true);
        assert_eq!(look.dragged(), Some((path, id)));
        assert_eq!(look.card_picture().unwrap().file, path);
        std::fs::rename(&movie, dir.path().join("earlier")).unwrap();
        std::fs::write(&movie, b"not a recording").unwrap();
        assert!(crate::banners::draggable(&look).is_none());
        assert_eq!(saved(id, true).dragged(), None);
        assert_eq!(saved(FileId::of(&movie).unwrap(), true).dragged(), None);
    }

    /// What its actions do once it's no longer open at its app (`x-olo-runs`), and the file it's about
    /// (`x-olo-file`): kept with it, through the history's file too; a click's said as what shows it.
    #[test]
    fn what_actions_run_and_the_file_its_about() {
        let dir = crate::test_dir::new("notes-runs-test-");
        let shot = dir.path().join("screenshot 4.png");
        image::RgbaImage::from_pixel(8, 5, image::Rgba([1, 2, 3, 255])).save(&shot).unwrap();
        let p = shot.to_string_lossy().into_owned();
        let id = FileId::of(&shot).unwrap();
        let receipt = id.to_string();
        let saved = |verb: &str| vec!["--saved".to_owned(), verb.to_owned(), p.clone(), receipt.clone()];
        let mut runs: HashMap<String, Vec<String>> = HashMap::new();
        for (key, verb) in [("default", "open"), ("copy", "copy"), ("delete", "delete"), ("nothing-of-its", "copy")] {
            runs.insert(key.into(), saved(verb));
        }
        // (One with too many arguments is left out; so is one that isn't what Screenshot is started with
        // for a note: another of its modes, or another option slipped in; an action whose verb isn't its
        // own; one on another file than the note's; one with another receipt.)
        runs.insert("show".into(), vec!["x".into(); 33]);
        runs.insert("edit".into(), vec!["--toggle-record".into()]);
        runs.insert("more".into(), vec!["--saved".into(), "copy".into(), "--record".into(), receipt.clone()]);
        runs.insert("trap".into(), saved("delete"));
        runs.insert("elsewhere".into(), vec!["--saved".into(), "copy".into(), "/home/a/precious.png".into(), receipt.clone()]);
        runs.insert("stale".into(), vec!["--saved".into(), "stale".into(), p.clone(), "1-2-3".into()]);
        let mut hints: HashMap<String, OwnedValue> = HashMap::new();
        hints.insert(hint::RUNS.into(), OwnedValue::try_from(zbus::zvariant::Value::from(runs)).unwrap());
        // (A file:// URI's escapes read once, for the picture as for the file.)
        hints.insert(hint::IMAGE.into(), s(&format!("file://{}", p.replace(' ', "%20"))));
        hints.insert(hint::FILE.into(), s(&format!("file://{}", p.replace(' ', "%20"))));
        hints.insert(hint::FILE_ID.into(), s(&receipt));
        hints.insert(hint::LENGTH.into(), OwnedValue::from(4u32));
        hints.insert("desktop-entry".into(), s("olo-screenshot"));
        hints.insert(hint::OUTPUT.into(), s("HEADLESS-2"));
        // (Its Delete called "Open" by whoever sent it: said as what it does.)
        let actions = ["default", "Open", "copy", "Copy", "show", "Show in Tracker", "edit", "Edit", "more", "More", "trap", "Open", "elsewhere", "Copy", "stale", "Stale", "delete", "Open"]
            .map(String::from)
            .to_vec();
        let n = note(9, false, "Screenshot".into(), "".into(), "screenshot 4.png".into(), "".into(), actions, &hints, -1);
        assert_eq!(n.output.as_deref(), Some("HEADLESS-2"));
        assert_eq!(n.show, saved("open"));
        assert_eq!(n.runs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["copy", "delete"]);
        assert_eq!(n.runs_for("delete"), Some(&saved("delete")[..]));
        assert_eq!((n.runs_for("show"), n.runs_for("default").map(|a| a[1].as_str())), (None, Some("open")));
        assert_eq!(n.actions.iter().find(|(k, _)| k == "delete").map(|(_, l)| l.as_str()), Some("Delete"));
        // The file as a path from the root (its escapes read), as its sender wrote it, and the picture as it was.
        assert_eq!(n.look.file.as_deref(), Some(p.as_str()));
        assert_eq!((n.look.file_id, n.look.image_id, n.look.image_size, n.look.image.as_deref()), (Some(id), Some(id), Some((8, 5)), Some(p.as_str())));
        assert_eq!((n.look.length, n.look.shown_only), (Some(4), false));
        let kept: crate::store::Entry = serde_json::from_str(&serde_json::to_string(&crate::store::Entry::from_note(&n, true)).unwrap()).unwrap();
        assert_eq!((kept.runs.clone(), kept.look.clone()), (n.runs.clone(), n.look.clone()));
        // No longer open at its app, its actions that run something are still its; the rest aren't.
        let mut closed = kept.clone();
        closed.live = false;
        let again = closed.to_note(None);
        assert_eq!(again.output, None, "a restored entry has no live capture display");
        assert_eq!(again.actions.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["copy", "delete"]);
        // Another file given its name between the save and the note: not the file its sender wrote, so not
        // known as it, and none of Screenshot's actions offered on it.
        for stale in ["1-2-3", "broken"] {
            hints.insert(hint::FILE_ID.into(), s(stale));
            let n = note(9, false, "Screenshot".into(), "".into(), "".into(), "".into(), vec!["copy".into(), "Copy".into()], &hints, -1);
            assert_eq!(n.output, None);
            assert_eq!((n.look.file_id, n.runs.len(), n.show.len()), (None, 0, 0));
            assert_eq!((n.look.image, n.look.image_id, n.look.image_size), (None, None, None), "a replacement picture was shown");
        }
        // A video has its own receipt. Its poster is a different file.
        let movie = dir.path().join("video.mp4");
        std::fs::write(&movie, b"recording").unwrap();
        let movie_id = FileId::of(&movie).unwrap();
        hints.insert(hint::FILE.into(), s(&movie.to_string_lossy()));
        hints.insert(hint::FILE_ID.into(), s(&movie_id.to_string()));
        let n = note(9, false, "Screenshot".into(), "".into(), "".into(), "".into(), vec![], &hints, -1);
        assert_eq!((n.look.file_id, n.look.image_id, n.look.image_size), (Some(movie_id), Some(id), Some((8, 5))));
        hints.remove(hint::FILE_ID);
        // A link is shown, never known as the file it names (nothing's dragged out through it); shown only, too.
        let link = dir.path().join("latest.png");
        std::os::unix::fs::symlink(&shot, &link).unwrap();
        hints.insert(hint::IMAGE.into(), s(&link.to_string_lossy()));
        hints.insert(hint::FILE.into(), s(&link.to_string_lossy()));
        hints.insert(hint::SHOWN_ONLY.into(), OwnedValue::from(true));
        let n = note(9, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, -1);
        assert_eq!((n.look.image.is_some(), n.look.image_id, n.look.file_id, n.look.shown_only), (true, None, None, true));
        assert_eq!(n.look.dragged(), None);
        hints.remove(hint::SHOWN_ONLY);
        // A relative file is nobody's.
        hints.insert(hint::FILE.into(), s("Videos/a.mp4"));
        assert_eq!(note(9, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, -1).look.file, None);
        // A pipe given as its picture (or a picture that isn't there) isn't waited on, and isn't shown.
        let fifo = dir.path().join("pipe.png");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        for picture in [fifo.to_string_lossy().into_owned(), dir.path().join("gone.png").to_string_lossy().into_owned()] {
            hints.insert(hint::IMAGE.into(), s(&picture));
            let started = std::time::Instant::now();
            let n = note(9, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, -1);
            assert!(started.elapsed() < Duration::from_secs(2), "{picture} was waited on");
            assert_eq!((n.look.image, n.look.image_id, n.look.image_size), (None, None, None), "{picture}");
        }
        hints.remove(hint::IMAGE);
        // The standard picture (`image-path`) the same: a pipe, a file that isn't there, one that isn't a
        // picture, none of them waited on or shown, and none of them the icon (the theme's loader would read
        // it whole, however large, and wait on a pipe); a theme icon's name given there is the icon.
        let text = dir.path().join("notes.png");
        std::fs::write(&text, "not a picture").unwrap();
        for picture in [fifo.to_string_lossy().into_owned(), dir.path().join("gone.png").to_string_lossy().into_owned(), format!("file://{}", text.display())] {
            hints.insert("image-path".into(), s(&picture));
            let started = std::time::Instant::now();
            let n = note(9, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, -1);
            assert!(started.elapsed() < Duration::from_secs(2), "{picture} was waited on");
            assert_eq!((n.picture.is_none(), n.icon), (true, None), "{picture}");
        }
        hints.insert("image-path".into(), s(&shot.to_string_lossy()));
        assert!(note(9, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, -1).picture.is_some());
        hints.insert("image-path".into(), s("dialog-information"));
        assert_eq!(note(9, false, "".into(), "".into(), "".into(), "".into(), vec![], &hints, -1).icon.as_deref(), Some("dialog-information"));
    }

    /// A note is its sender's: another connection naming its number gets a note of its own, closes nothing
    /// of it, and hears nothing done with it (two live senders each knowing number 5); a number nobody owns
    /// now (none sent it on this run, its sender left, a GTK app's) is nobody's to take, the asker given a
    /// number of its own; and a close of a generation its sender has sent again since lets go of nothing.
    #[test]
    fn a_note_is_its_senders() {
        let mut owners = Owners::default();
        let first = owners.claim(5, Some(":1.10".into()));
        assert!(owners.may(5, Some(":1.10")) && !owners.may(5, Some(":1.20")) && !owners.may(5, None));
        assert_eq!(owners.of(5), Some((":1.10", first)));
        assert!(!owners.may(6, Some(":1.20")), "a number nobody has is nobody's to take");
        owners.claim(6, Some(":1.20".into()));
        // Sent again by its sender (replacing itself): a new generation; the close of the one before, queued
        // meanwhile, lets go of nothing.
        let again = owners.claim(5, Some(":1.10".into()));
        assert!(again > first);
        owners.retire(5, first);
        assert_eq!(owners.of(5), Some((":1.10", again)), "the close of the one before took the new one's owner");
        owners.retire(5, again);
        assert_eq!(owners.of(5), None);
        owners.claim(5, Some(":1.10".into()));
        owners.gone(":1.10");
        assert_eq!((owners.of(5).is_some(), owners.of(6).map(|(s, _)| s)), (false, Some(":1.20")));
        assert!(!owners.may(5, Some(":1.20")), "its sender gone, it's nobody's to take");
        let shared: SharedOwners = std::sync::Arc::new(olo_sync::Mutex::new(owners));
        let action = |id| BusSignal::Action(id, "default".into());
        assert_eq!((told_to(&shared, &action(6)).as_deref(), told_to(&shared, &action(5))), (Some(":1.20"), None));
    }

    /// A service on a bus that isn't there, so the bus can't be asked
    /// about a note's sender, and what it tells the UI.
    fn without_bus() -> (Service, std::sync::mpsc::Receiver<In>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let service = Service {
            next: std::sync::Arc::new(AtomicU32::new(1)),
            senders: Default::default(),
            owners: Default::default(),
            tags: Default::default(),
            prepare: std::sync::Arc::new(|_| {}),
            to_ui: Box::new(move |m| {
                let _ = tx.send(m);
            }),
            address: Some(format!("unix:path={}", dir.path().join("no-bus").display())),
            checks: Default::default(),
            deskbars: Default::default(),
        };
        (service, rx, dir)
    }

    /// A note from a sender the bus can't say is there (its connection
    /// broken or stuck) that would have no close box gets one: its sender
    /// may have gone before it was read, and then nothing would take it
    /// down. Before, the bus's silence was taken to mean the sender was
    /// there, and such a note stayed on screen for good.
    #[test]
    fn a_note_whose_sender_the_bus_cant_vouch_for_has_a_close_box() {
        let (service, ui, _dir) = without_bus();
        let hints: HashMap<String, OwnedValue> = [hint::NO_CLOSE, "transient"].into_iter().map(|k| (k.to_owned(), OwnedValue::from(true))).collect();
        let id = service.notify_from(Some(":1.42".into()), "Files".into(), 0, "".into(), "Copying".into(), "".into(), vec![], hints, 0);
        let Ok(In::Show(note)) = ui.try_recv() else { panic!("the note wasn't shown") };
        assert_eq!((note.id, note.sender.as_deref()), (id, Some(":1.42")));
        assert!(!note.no_close, "a note whose sender the bus couldn't vouch for had no close box");
    }

    /// A note shaped as Deskbar's session notice from a sender the bus
    /// can't be asked about is no word on who sent it: the next such note
    /// asks again. Before, the failure was kept as "not Deskbar" for as
    /// long as the sender stayed, and Deskbar's notice went unseen under
    /// Do Not Disturb at every act after.
    #[test]
    fn a_deskbar_check_the_bus_couldnt_answer_is_asked_again() {
        let (service, ui, _dir) = without_bus();
        let hints: HashMap<String, OwnedValue> = [hint::NO_CLOSE, "transient", hint::ANSWERS].into_iter().map(|k| (k.to_owned(), OwnedValue::from(true))).collect();
        service.notify_from(Some(":1.7".into()), "Deskbar".into(), 0, "".into(), "Logging out…".into(), "".into(), vec![], hints, 0);
        let Ok(In::Show(note)) = ui.try_recv() else { panic!("the note wasn't shown") };
        assert!(!note.own);
        assert!(service.deskbars.lock().unwrap().get(":1.7").is_none(), "a check the bus couldn't answer was kept as the sender's answer");
    }

    /// A Deskbar check this computer can't make for a moment (no file can
    /// be opened, `EMFILE`) says nothing of who sent the note, and nothing
    /// is kept: the next such note asks again. Before, it was kept as "not
    /// Deskbar" for as long as the sender stayed, and Deskbar's notice
    /// went unseen under Do Not Disturb at every act after. (In a process
    /// of its own, the test program started again for this test alone:
    /// the limit is the whole process's.)
    #[test]
    fn a_deskbar_check_that_cant_open_a_file_is_asked_again() {
        use std::os::fd::FromRawFd as _;
        const CHILD: &str = "OLO_TEST_DESKBAR_CHECK";
        const ARGS: [&str; 4] = ["--exact", "server::tests::a_deskbar_check_that_cant_open_a_file_is_asked_again", "--nocapture", "--test-threads=1"];
        const RAN: &str = "the Deskbar check ran in a process of its own";
        // (The child only as this test starts it: a value it inherited,
        // or this test run with others, never lowers the limit they share.)
        let started_here = std::env::var(CHILD).is_ok_and(|v| v == std::os::unix::process::parent_id().to_string());
        if !(started_here && std::env::args().skip(1).eq(ARGS)) {
            let out = std::process::Command::new(std::env::current_exe().unwrap()).args(ARGS).env(CHILD, std::process::id().to_string()).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "the check failed in its own process: {said}{}", String::from_utf8_lossy(&out.stderr));
            // (`--exact` that matches nothing passes too.)
            assert!(said.contains(RAN) && said.contains(" 1 passed;"), "the check didn't run in its own process: {said}");
            return;
        }
        // SAFETY: pidfd_open of this process, with no flags.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) };
        assert!(raw >= 0, "no pidfd: {}", std::io::Error::last_os_error());
        // SAFETY: the descriptor just opened, this test's alone.
        let pidfd = zbus::zvariant::OwnedFd::from(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as i32) });
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: one rlimit, valid for the call.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
        // (The soft limit put at the lowest descriptor free now, so the next
        // open fails; the hard limit as it was, so it can be put back.)
        // SAFETY: F_DUPFD of a descriptor this test holds, closed at once.
        let free = unsafe { libc::fcntl(raw as i32, libc::F_DUPFD, 0) };
        assert!(free >= 0);
        // SAFETY: the descriptor just made.
        unsafe { libc::close(free) };
        let low = libc::rlimit { rlim_cur: free as libc::rlim_t, rlim_max: limit.rlim_max };
        // SAFETY: one rlimit, valid for the call; only the soft limit lowered.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
        let starved = is_deskbar(&pidfd);
        // SAFETY: as above; the soft limit put back under the same hard one.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        assert_eq!(starved, None, "a check that couldn't open a file was kept as an answer");
        assert_eq!(is_deskbar(&pidfd), Some(false), "the test program was taken for Deskbar");
        println!("{RAN}");
    }

    /// A sender's note replaced, by its number or by its tag, after its
    /// close was decided and before the close is told: the replacement
    /// gets a number of its own. Before, the number was let go of only
    /// once the close had been told, and a replacement in between took
    /// it again: its sender, told of the close, forgot the new note, and
    /// its buttons then reached nobody.
    #[test]
    fn a_note_replaced_as_its_close_is_told_gets_a_number_of_its_own() {
        let (service, ui, _dir) = without_bus();
        let hints = |tagged: bool| -> HashMap<String, OwnedValue> { if tagged { [("x-canonical-private-synchronous".to_owned(), s("volume"))].into_iter().collect() } else { HashMap::new() } };
        let send = |replaces, tagged| service.notify_from(Some(":1.10".into()), "Sound".into(), replaces, "".into(), "Volume".into(), "".into(), vec![], hints(tagged), -1);
        for tagged in [false, true] {
            let first = send(0, tagged);
            let Ok(In::Show(note)) = ui.try_recv() else { panic!("the note wasn't shown") };
            let close = BusSignal::Closed(first, Some(note.generation), Reason::Expired);
            assert_eq!(told_to(&service.owners, &close).as_deref(), Some(":1.10"), "its close wasn't told to its sender");
            let again = send(if tagged { 0 } else { first }, tagged);
            assert_ne!(again, first, "a replacement took the number of a note whose close was on its way (tagged: {tagged})");
            let _ = ui.try_recv();
        }
    }

    /// A file hint is a whole path, or a file:// URI of this computer's, read once; anything else is no file.
    #[test]
    fn a_file_is_one_here() {
        assert_eq!(local_path("/home/a/Pictures/a.png").as_deref(), Some("/home/a/Pictures/a.png"));
        assert_eq!(local_path("file:///home/a/My%20Shot.png").as_deref(), Some("/home/a/My Shot.png"));
        assert_eq!(local_path("file://localhost/home/a/b.png").as_deref(), Some("/home/a/b.png"));
        // (Read once: an escaped escape is a percent sign.)
        assert_eq!(local_path("file:///a/100%2525.png").as_deref(), Some("/a/100%25.png"));
        // (A plain path is taken as it is.)
        assert_eq!(local_path("/a/100%20.png").as_deref(), Some("/a/100%20.png"));
        for bad in [
            "file://other-machine/home/a/b.png",
            "file://",
            "file:///a/%2",
            "file:///a/%zz.png",
            "file:///a/b.png?x",
            "file:///a/%00.png",
            "Videos/a.mp4",
            "",
            "~/a.png",
            "http://x/a.png",
            "file:///a/%ff.png",
        ] {
            assert_eq!(local_path(bad), None, "{bad:?}");
        }
    }

    /// StyledEdit's and Viewer's Save All notices: Show in Tracker starts
    /// the app with one receipt, never a file or another option.
    #[test]
    fn save_all_actions_accept_one_receipt_and_no_file_arguments() {
        let word = format!("--show-saved={}", "01abcdef".repeat(8));
        for (entry, app) in [("olo-styled-edit.desktop", "StyledEdit"), ("olo-viewer.desktop", "Viewer")] {
            let make = |args: Vec<String>| {
                let mut hints = HashMap::new();
                hints.insert("desktop-entry".into(), s(entry));
                let runs: HashMap<String, _> = ["default", "show", "other"].into_iter().map(|k| (k.to_owned(), args.clone())).collect();
                hints.insert(hint::RUNS.into(), OwnedValue::try_from(zbus::zvariant::Value::from(runs)).unwrap());
                let actions = ["default", "Open", "show", "Show in Tracker", "other", "Other"].map(String::from).to_vec();
                note(1, false, app.into(), String::new(), String::new(), String::new(), actions, &hints, -1)
            };
            let good = make(vec![word.clone()]);
            assert_eq!(good.show, std::slice::from_ref(&word), "{app}");
            assert_eq!(good.runs, [("show".to_owned(), vec![word.clone()])], "{app}");
            for args in [
                vec![word.clone(), "/work/other".into()],
                vec!["--show-saved".into(), "01abcdef".repeat(8)],
                vec![word[..word.len() - 1].into()],
                vec![format!("{word}0")],
                vec![word.replace('f', "F")],
                vec![word.replace('f', "/")],
                vec!["--show-saved=".into()],
            ] {
                let bad = make(args);
                assert!(bad.show.is_empty() && bad.runs.is_empty(), "{app}");
            }
        }
    }

    /// Olo's apps are started again for a note only as they are for one: the option they show (or do) a
    /// note's thing with, and its words, none of them another option; never another mode, nor anything for
    /// an app that isn't one of Olo's.
    #[test]
    fn an_app_is_started_again_only_as_it_is_for_a_note() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let ok = |e: &str, a: &[&str]| crate::relaunch_allowed(Some(e), &v(a));
        assert!(ok("olo-terminal", &["--show-shell", "17"]) && ok("olo-terminal.desktop", &["--show-shell", "17"]));
        assert!(ok("olo-calendar", &["--show", "https://x/work/0.ics", "2026-11-18T14:00:00"]) && ok("olo-todo", &["--show", "uid-1"]));
        let show = ["--show", "uid-1", "--list", "Home office"];
        assert!(ok("olo-todo.desktop", &show));
        assert!(!ok("olo-calendar", &show));
        for other in ["", "--done", "line\0break"] {
            assert!(!ok("olo-todo", &["--show", other, "--list", "Work"]));
            assert!(!ok("olo-todo", &["--show", "uid-1", "--list", other]));
        }
        assert!(!ok("olo-todo", &["--show", "uid-1", "--done", "Work"]));
        assert!(!ok("olo-todo", &["--show", "uid-1", "--list", "../Work"]));
        assert!(!ok("olo-todo", &["--show", "uid-1", "--list", "Work", "more"]));
        assert!(ok("olo-rex", &["--focus-block", "h", "s", "block:1"]) && ok("olo-rex", &["--session", "first", "work"]) && ok("olo-rex", &["--focus-host", "h"]));
        let incident = ["--network", "network-0a1234567812345678123456"];
        let allowed = |key| crate::relaunch_for(Some("olo-doctor"), key, &v(&incident), None, None);
        assert!(allowed("default") && allowed("open"));
        assert!(!allowed("close") && !ok("olo-doctor", &["--fix", incident[1]]));
        assert!(!ok("olo-doctor", &["--network", "Ethernet"]) && !ok("olo-doctor", &["--network", incident[1], "extra"]));
        assert!(ok("olo-screenshot", &["--saved", "delete", "/home/a/s.png", "1-2-3"]));
        assert!(!ok("olo-screenshot", &["--toggle-record"]), "another mode");
        assert!(!ok("olo-screenshot", &["--saved", "delete", "/home/a/s.png"]), "too few words");
        assert!(!ok("olo-screenshot", &["--saved", "delete", "/home/a/s.png", "1-2-3", "--record"]), "too many");
        assert!(!ok("olo-screenshot", &["--saved", "copy", "--record", "1-2-3"]), "an option slipped in");
        assert!(!ok("olo-terminal", &["-e", "rm -rf ~"]) && !ok("olo-terminal", &["--show-shell", ""]));
        assert!(!ok("org.gnome.Calendar", &["--show", "a", "b"]) && !crate::relaunch_allowed(None, &v(&["--show-shell", "1"])));
        assert!(ok("olo-preferences", &["keyboard"]) && !ok("olo-preferences", &["keyboard", "network"]) && !ok("olo-preferences", &["backup"]));
        assert!(!ok("olo-terminal", &[]));
        assert!(!crate::show_what(Some("olo-terminal"), &v(&["-e", "sh"])), "refused before anything's started");
        // Screenshot's, each action its own verb, on the note's own file as it came; never a default Delete.
        let id = Some(FileId(1, 2, 3));
        let file = Some("/home/a/s.png");
        let for_key = |key: &str, a: &[&str]| crate::relaunch_for(Some("olo-screenshot"), key, &v(a), file, id);
        assert!(for_key("default", &["--saved", "open", "/home/a/s.png", "1-2-3"]) && for_key("delete", &["--saved", "delete", "/home/a/s.png", "1-2-3"]));
        assert!(!for_key("default", &["--saved", "delete", "/home/a/s.png", "1-2-3"]), "a click that deletes");
        assert!(!for_key("copy", &["--saved", "delete", "/home/a/s.png", "1-2-3"]), "a Copy that deletes");
        assert!(!for_key("delete", &["--saved", "delete", "/home/a/other.png", "1-2-3"]), "another file than the note's");
        assert!(!for_key("delete", &["--saved", "delete", "/home/a/s.png", "1-2-4"]), "another receipt");
        assert!(!crate::relaunch_for(Some("olo-screenshot"), "delete", &v(&["--saved", "delete", "/home/a/s.png", "1-2-3"]), file, None), "a file not known as it came");
        assert!(!for_key("wipe", &["--saved", "delete", "/home/a/s.png", "1-2-3"]), "an action Screenshot doesn't have");
        assert!(crate::relaunch_for(Some("olo-terminal"), "default", &v(&["--show-shell", "17"]), None, None), "others' as before");
        // Remote Desktop's notices open its panel, and Preferences is
        // started for nothing else (a backup made, another panel).
        assert!(crate::relaunch_for(Some("olo-preferences"), "default", &v(&["remote-desktop"]), None, None));
        assert!(!ok("olo-preferences", &["--export", "/home/a/x.olo-backup"]) && !ok("olo-preferences", &["backup"]) && !ok("olo-preferences", &["remote-desktop", "x"]));
    }

    /// A Browser download notice's Show in Tracker (`x-olo-runs`: `--reveal` and a path) is kept for that app
    /// and that action alone, with a path that names one file, whole or not at all. Browser's own program is
    /// never started with it: an older Browser would open the file as a page.
    #[test]
    fn a_download_notice_shows_only_its_own_file_in_tracker() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let file = "/home/a/Downloads/it's a résumé (2).html";
        let reveals = |entry: &str, key: &str, a: &[&str]| crate::reveals(Some(entry), key, &v(a)).map(|p| p.to_owned());
        assert_eq!(reveals("olo-browser", "reveal", &["--reveal", file]), Some(file.into()));
        assert_eq!(reveals("olo-browser.desktop", "reveal", &["--reveal", file]), Some(file.into()));
        // Another app's note, a click, another action, or other words.
        assert_eq!(reveals("olo-terminal", "reveal", &["--reveal", file]), None);
        assert_eq!(reveals("org.mozilla.firefox", "reveal", &["--reveal", file]), None);
        assert_eq!(crate::reveals(None, "reveal", &v(&["--reveal", file])), None);
        assert_eq!(reveals("olo-browser", "default", &["--reveal", file]), None);
        assert_eq!(reveals("olo-browser", "open", &["--reveal", file]), None);
        for words in [&["--show", file][..], &["--reveal"], &[file], &["--reveal", file, file], &["--private", "--reveal", file]] {
            assert_eq!(reveals("olo-browser", "reveal", words), None, "{words:?}");
        }
        // A path that isn't written out whole could name another file, or none.
        for path in [
            "",
            "/",
            "Downloads/a.dat",
            "~/a.dat",
            "file:///home/a/a.dat",
            "rex://host/home/a/a.dat",
            "/home/a/../b/a.dat",
            "/home/a/./a.dat",
            "/home/a//a.dat",
            "/home/a/Downloads/",
            "/home/a/a\0.dat",
            "--private",
        ] {
            assert_eq!(reveals("olo-browser", "reveal", &["--reveal", path]), None, "{path:?}");
        }
        assert!(crate::relaunch_for(Some("olo-browser"), "reveal", &v(&["--reveal", file]), None, None));
        assert!(!crate::relaunch_for(Some("olo-browser"), "default", &v(&["--reveal", file]), None, None));
        // Never words for Browser's program, as a click or as an action.
        assert!(!crate::relaunch_allowed(Some("olo-browser"), &v(&["--reveal", file])));
        assert!(!crate::run_what(Some("olo-browser"), &v(&["--reveal", file])) && !crate::show_what(Some("olo-browser"), &v(&["--reveal", file])));
        assert!(!crate::act_what(Some("olo-browser"), "default", &v(&["--reveal", file])));
        // As a notice comes: kept beside its button, and a click still only brings Browser forward.
        let runs = |path: &str| OwnedValue::try_from(zbus::zvariant::Value::from(HashMap::from([("reveal".to_owned(), v(&["--reveal", path]))]))).unwrap();
        let from = |entry: &str, path: &str| {
            let hints = HashMap::from([("desktop-entry".to_owned(), s(entry)), (hint::RUNS.to_owned(), runs(path))]);
            note(9, false, "Browser".into(), "".into(), "a.html".into(), "".into(), v(&["reveal", "Show in Tracker"]), &hints, -1)
        };
        let n = from("olo-browser", file);
        assert_eq!((n.runs_for("reveal"), n.show.is_empty()), (Some(&v(&["--reveal", file])[..]), true));
        // No longer open at Browser, the button is still its.
        let mut closed = crate::store::Entry::from_note(&n, true);
        closed.live = false;
        assert_eq!(closed.actions_now(), [("reveal".to_owned(), "Show in Tracker".to_owned())]);
        assert!(from("olo-terminal", file).runs.is_empty());
        // The longest names a folder can hold come through whole. A path past the hint's bound is left
        // out, never cut to another file's name.
        let deep = format!("/{}", vec!["é".repeat(127) + "a"; 15].join("/"));
        assert_eq!(from("olo-browser", &deep).runs_for("reveal").map(|a| a[1].as_str()), Some(deep.as_str()));
        assert!(from("olo-browser", &format!("/{}", "a".repeat(4096))).runs.is_empty());
    }

    #[test]
    fn image_data() {
        // 2×1 RGB with a padded row.
        let v = zbus::zvariant::Value::from((2i32, 1i32, 8i32, false, 8i32, 3i32, vec![255u8, 0, 0, 0, 255, 0, 9, 9]));
        let p = picture(&OwnedValue::try_from(v).unwrap()).unwrap();
        assert_eq!((p.width, p.height), (2, 1));
        assert_eq!(p.rgba, [255, 0, 0, 255, 0, 255, 0, 255]);
        let bad = zbus::zvariant::Value::from((2i32, 1i32, 8i32, true, 8i32, 3i32, vec![0u8; 8]));
        assert!(picture(&OwnedValue::try_from(bad).unwrap()).is_none());
        // A row stride that's negative, shorter than its row, or a last row cut short: nothing, never a
        // picture read out of rows over each other or past the end.
        let bad = |w: i32, h: i32, stride: i32, data: Vec<u8>| picture(&OwnedValue::try_from(zbus::zvariant::Value::from((w, h, stride, false, 8i32, 3i32, data))).unwrap()).is_none();
        assert!(bad(2, 2, -6, vec![0; 12]), "a negative stride");
        assert!(bad(2, 2, 3, vec![0; 12]), "a stride shorter than its row");
        assert!(bad(2, 2, 6, vec![0; 11]), "the last row cut short");
        assert!(bad(0, 2, 6, vec![]) && bad(2, -1, 6, vec![]), "no size");
        assert!(bad(2, 1, 6, vec![0; 64]), "far more than its rows take");
        // Two rows, each padded: read as it says.
        let v = zbus::zvariant::Value::from((1i32, 2i32, 4i32, false, 8i32, 3i32, vec![1u8, 2, 3, 0, 4, 5, 6]));
        assert_eq!(picture(&OwnedValue::try_from(v).unwrap()).unwrap().rgba, [1, 2, 3, 255, 4, 5, 6, 255]);
    }
}
