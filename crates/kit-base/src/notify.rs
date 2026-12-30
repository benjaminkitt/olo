//! Desktop notifications for Olo's own apps, through the session's
//! notification service (org.freedesktop.Notifications; Olo's is
//! apps/notifications). The bus is talked to on a thread of its own, so a
//! slow or missing service never holds up a frame. A [`Notifier`] hands
//! out [`NoteId`]s; showing again with the same id updates that
//! notification in place (a progress note as a job goes on). What the
//! user does with one comes back to `App::message`
//! as a [`NoteEvent`].
//!
//! ```ignore
//! let notes = Notifier::new(cx.proxy(), "Tracker", "olo-tracker");
//! let id = notes.show(None, Note::progress("Copying 3 items", 0.4));
//! notes.show(Some(id), Note::new("Copied 3 items").action("show", "Show"));
//! // later, in App::message: NoteEvent::Action { id, key: "show", .. }
//! ```
//!
//! A note can say how it should look (the `x-olo-*` hints of
//! [`olo_protocol::notifications::hint`]): `.accent(rgb)`, `.subtitle()`,
//! `.badge()`, `.field(label, value)`, `.image(path)` (a picture shown
//! large), `.style(NoteStyle::Message)` and `.size(CardSize::Large)`;
//! what it is about, `.file(path)` (its picture dragged out is that
//! file); and what each of its actions does once this app has gone,
//! `.runs(key, args)`, for a program that doesn't stay (Screenshot's
//! saved picture: Open, Copy, Delete from the history an hour on).

pub mod settings;

use olo_sync::{Condvar, Mutex};
use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use olo_protocol::{CardSize, NoteLook, NoteStyle, notifications::hint};

use crate::Proxy;
use zbus::blocking::Connection;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// The path and interface of the calls that every notifications service
/// takes.
const SERVICE: (&str, &str) = (PATH, NAME);

/// One of ours (stable across updates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NoteId(u64);

/// How it looks and behaves (Haiku's notification types).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NoteKind {
    #[default]
    Information,
    /// Wants attention (a message for you): its own look, and a sound.
    Important,
    /// Something went wrong: a stop sign beside its title, a sound; it
    /// stays until dismissed, and is sent as urgent (it comes through
    /// Do Not Disturb).
    Error,
    /// A job under way, with a bar.
    Progress,
}

/// A notification to show.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Note {
    pub summary: String,
    /// Plain text (escaped for the service).
    pub body: String,
    /// An icon name; the app's own by default.
    pub icon: Option<String>,
    pub kind: NoteKind,
    /// 0–1, for progress notes.
    pub progress: Option<f32>,
    /// (key, label); "default" is a click on the notification itself.
    pub actions: Vec<(String, String)>,
    /// Stays until dismissed.
    pub sticky: bool,
    /// Can be answered with text from the banner (KDE's `inline-reply`
    /// action), this its field's placeholder.
    pub reply: Option<String>,
    /// Not kept in the history (a progress note that will be replaced).
    pub transient: bool,
    /// No close box: it goes when its sender takes it down, or goes
    /// itself ([`Note::no_close`]).
    pub no_close: bool,
    /// No sound.
    pub silent: bool,
    /// Freedesktop sound name and volume as a percentage of its recorded level.
    pub cue: Option<(String, u8)>,
    /// How it looks, beyond its kind.
    pub look: NoteLook,
    /// Where a capture's banner belongs while that display is connected.
    pub output: Option<String>,
    /// What shows the thing it's about ([`Note::shows`]).
    pub shows: Vec<String>,
    /// What its actions do once it's no longer open at this app
    /// ([`Note::runs`]): (key, arguments).
    pub runs: Vec<(String, Vec<String>)>,
}

impl Note {
    pub fn new(summary: impl Into<String>) -> Note {
        Note { summary: summary.into(), ..Default::default() }
    }

    /// Show a saved capture's banner on the display it came from.
    pub fn on_output(mut self, output: String) -> Self {
        self.output = Some(output);
        self
    }

    /// A job under way, `fraction` done.
    pub fn progress(summary: impl Into<String>, fraction: f32) -> Note {
        Note { summary: summary.into(), kind: NoteKind::Progress, progress: Some(fraction.clamp(0.0, 1.0)), transient: true, silent: true, ..Default::default() }
    }

    /// Ask for a theme sound at a fraction of its recorded level. The
    /// desktop's quiet hours, volume and per-app settings still apply.
    pub fn cue(mut self, name: impl Into<String>, volume: f32) -> Note {
        self.cue = Some((name.into(), (volume.clamp(0.0, 1.0) * 100.0).round() as u8));
        self
    }

    pub fn body(mut self, body: impl Into<String>) -> Note {
        self.body = body.into();
        self
    }

    pub fn icon(mut self, icon: impl Into<String>) -> Note {
        self.icon = Some(icon.into());
        self
    }

    pub fn kind(mut self, kind: NoteKind) -> Note {
        self.kind = kind;
        self
    }

    /// What shows the thing this note is about, for as long as the note
    /// is in the history: arguments for this app's own program, which
    /// the notifications centre starts with them when the note is
    /// clicked after it closed (as things moved on, or after either
    /// program started again), where it could otherwise only bring the
    /// app forward. Open still, its `default` action is run as ever:
    /// give both, doing the same.
    pub fn shows(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Note {
        self.shows = args.into_iter().map(Into::into).collect();
        self
    }

    /// Keep this note unread when a different tab or pane of the same app
    /// is in front. Handle the default action and withdraw the note when
    /// its target is seen. Only the sender knows which target to show.
    pub fn live_target(mut self) -> Note {
        self.look.live_target = true;
        self
    }

    pub fn action(mut self, key: impl Into<String>, label: impl Into<String>) -> Note {
        self.actions.push((key.into(), label.into()));
        self
    }

    /// What action `key` does, run by the centre whatever this app is
    /// doing: arguments for this app's own program, which the
    /// notifications centre starts with them when the action is chosen,
    /// the app open or not (sent to an app about to end, an action went
    /// unheard), and the note then closed here ([`NoteEvent::Closed`])
    /// but for a resident one; once the app has gone its button stays.
    /// Only for an action that needs nothing of the running app (a saved
    /// file's Copy or Delete): one that does is an ordinary action, and
    /// a click is [`Note::shows`]. The program started is to make sure of
    /// what it's asked to act on (any program may send a note that says
    /// it's this app's).
    pub fn runs(mut self, key: impl Into<String>, args: impl IntoIterator<Item = impl Into<String>>) -> Note {
        let key = key.into();
        self.runs.retain(|(k, _)| *k != key);
        self.runs.push((key, args.into_iter().map(Into::into).collect()));
        self
    }

    /// The file the note is about (a screenshot, a recording): its large
    /// picture ([`Note::image`]) pressed and dragged out of it is that
    /// file. Without one, the picture's own file is.
    pub fn file(mut self, path: impl AsRef<std::path::Path>) -> Note {
        self.look.file = Some(path.as_ref().to_string_lossy().into_owned());
        self
    }

    /// Action `key` stands apart from the rest, at the start of their
    /// row, as a BAlert's leftmost button with `B_OFFSET_SPACING`: a
    /// Delete away from the Copy a person reaches for.
    pub fn apart(mut self, key: impl Into<String>) -> Note {
        self.look.apart = Some(key.into());
        self
    }

    /// How long what its large picture shows plays (a recording's), said
    /// on the picture as a player would ("▶ 0:04").
    pub fn length(mut self, seconds: f64) -> Note {
        self.look.length = Some(seconds.max(0.0).round().min(f64::from(u32::MAX)) as u32);
        self
    }

    /// The file it's about ([`Note::file`]) as this program wrote it
    /// (`x-olo-file-id`): the service takes the file only if it's still
    /// that one.
    pub fn file_as(mut self, path: impl AsRef<std::path::Path>, id: olo_protocol::notifications::FileId) -> Note {
        self.look.file = Some(path.as_ref().to_string_lossy().into_owned());
        self.look.file_id = Some(id);
        self
    }

    /// Its file and picture shown, never handed on (`x-olo-shown-only`):
    /// one this program can't vouch for.
    pub fn shown_only(mut self) -> Note {
        self.look.shown_only = true;
        self
    }

    /// Its actions its answer (`x-olo-answers`): each shown as a button,
    /// one above another where they don't fit side by side, none left
    /// to its menu alone.
    pub fn answers(mut self) -> Note {
        self.look.answers = true;
        self
    }

    pub fn sticky(mut self, on: bool) -> Note {
        self.sticky = on;
        self
    }

    /// Under way until its sender takes it down, with no close box: its
    /// buttons are the way out (`x-olo-no-close`). It stays on the screen,
    /// a button chosen too, is kept out of the history, and goes when its
    /// sender does.
    pub fn no_close(mut self) -> Note {
        self.no_close = true;
        self.transient = true;
        self.sticky = true;
        self
    }

    /// Answerable with text from the banner itself (a chat message): a
    /// reply field whose placeholder is `placeholder` ("Reply to Ann").
    /// The answer comes back as [`NoteEvent::Replied`].
    pub fn reply(mut self, placeholder: impl Into<String>) -> Note {
        self.reply = Some(placeholder.into());
        self
    }

    /// The app's colour, for the card's band and badge.
    pub fn accent(mut self, rgb: [u8; 3]) -> Note {
        self.look.accent = Some(rgb);
        self
    }

    /// A line under the title.
    pub fn subtitle(mut self, text: impl Into<String>) -> Note {
        self.look.subtitle = Some(text.into());
        self
    }

    /// A short tag beside the title.
    pub fn badge(mut self, text: impl Into<String>) -> Note {
        self.look.badge = Some(text.into());
        self
    }

    /// A row of its little table of facts.
    pub fn field(mut self, label: impl Into<String>, value: impl Into<String>) -> Note {
        self.look.fields.push((label.into(), value.into()));
        self
    }

    /// A picture to show large (a screenshot, a photo).
    pub fn image(mut self, path: impl AsRef<std::path::Path>) -> Note {
        self.look.image = Some(path.as_ref().to_string_lossy().into_owned());
        self
    }

    pub fn style(mut self, style: NoteStyle) -> Note {
        self.look.style = style;
        self
    }

    /// How big a card it wants in the history.
    pub fn size(mut self, size: CardSize) -> Note {
        self.look.size = size;
        self
    }
}

/// What came back, as an app message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteEvent {
    /// An action was chosen (`"default"`: the notification was clicked),
    /// with the activation token to raise a window with, when there is one.
    Action { id: NoteId, key: String, token: Option<String> },
    /// It was answered from its reply field ([`Note::reply`]).
    Replied { id: NoteId, text: String },
    /// It went (expired, dismissed or closed).
    Closed { id: NoteId },
}

enum Ask {
    Show(NoteId, Box<Note>, bool),
    Cue(String, u8),
    Close(NoteId),
    Seen(NoteId),
    /// The count, and what waits where it's said (None: a count alone).
    Badge(u32, Option<Vec<olo_protocol::notifications::Waits>>),
    /// Told once what was asked before it has been sent ([`Notifier::sync`]):
    /// whether all of it was, since the last time asked.
    Sync(mpsc::Sender<bool>),
}

/// Shows an app's notifications. Clones share the sender and its listener.
#[derive(Clone)]
pub struct Notifier {
    to: mpsc::Sender<Ask>,
    next: Arc<AtomicU64>,
    /// How far the app has been told what the user did.
    told: Arc<Told>,
}

impl Notifier {
    /// Play a theme sound with this app’s notification rules and no banner.
    /// On older notification services this has no effect.
    pub fn play_cue(&self, name: &str, volume: f32) {
        let percent = (volume.clamp(0.0, 1.0) * 100.0).round() as u8;
        if percent != 0 {
            let _ = self.to.send(Ask::Cue(name.to_owned(), percent));
        }
    }

    /// `app` is the name shown, `desktop_entry` the app's id
    /// (`olo-tracker`), for its icon and for bringing it forward.
    pub fn new(proxy: Proxy, app: &str, desktop_entry: &str) -> Notifier {
        Notifier::with_events(app, desktop_entry, move |e| proxy.send(e))
    }

    /// For a program without windows (a helper the window server
    /// starts): what the user does comes to `events`, on a thread of the
    /// notifier's, one at a time and in the order the service sent it.
    /// Nothing else the notifier does waits for `events` to return, but
    /// [`Notifier::delivered`].
    pub fn with_events(app: &str, desktop_entry: &str, events: impl Fn(NoteEvent) + Send + Sync + 'static) -> Notifier {
        let (to, from) = mpsc::channel();
        let (app, entry) = (app.to_owned(), desktop_entry.to_owned());
        let delivery = Delivery::new(Arc::new(events));
        let told = delivery.told.clone();
        let _ = std::thread::Builder::new().name("notify".into()).spawn(move || run(from, delivery, app, entry));
        Notifier { to, next: Arc::new(AtomicU64::new(1)), told }
    }

    /// One whose notifications go nowhere, and which connects to no bus:
    /// for a test of a program that notifies, which must not reach the
    /// account's session.
    pub fn unconnected() -> Notifier {
        let (to, _) = mpsc::channel();
        Notifier { to, next: Arc::new(AtomicU64::new(1)), told: Arc::default() }
    }

    /// Show `note`, or update the one `id` names; its id.
    pub fn show(&self, id: Option<NoteId>, note: Note) -> NoteId {
        self.queue(id, note, false)
    }

    /// Show a saved capture only on a service that can hide its banner
    /// from the next picture. A desktop upgrade can replace the service
    /// between taking the picture and saving it.
    pub fn show_after_capture(&self, note: Note) -> NoteId {
        self.queue(None, note, true)
    }

    fn queue(&self, id: Option<NoteId>, note: Note, needs_hold: bool) -> NoteId {
        let id = id.unwrap_or_else(|| self.new_id());
        // A close can arrive while the sender is still busy with a
        // different note. Count the update as soon as we queue it.
        let mut updates = self.told.updates.lock().unwrap();
        if self.to.send(Ask::Show(id, Box::new(note), needs_hold)).is_ok() {
            *updates.entry(id).or_default() += 1;
        }
        id
    }

    /// An id no note has had, for a note shown later with it: what the
    /// app's own listener can be told of before the note goes, so that
    /// whatever is done with the note finds the app ready for it.
    pub fn new_id(&self) -> NoteId {
        NoteId(self.next.fetch_add(1, Ordering::Relaxed))
    }

    pub fn close(&self, id: NoteId) {
        let _ = self.to.send(Ask::Close(id));
    }

    /// The person has seen what `id` is about, in the app itself (the
    /// tab it names is the one showing, in the window in front): it's
    /// read, and leaves the screen. An app says this for a notification
    /// about one place within it; one about the app as a whole is read
    /// by its window being gone to, with nothing said. (Where the
    /// notifications aren't Olo's, it only closes.)
    pub fn seen(&self, id: NoteId) {
        let _ = self.to.send(Ask::Seen(id));
    }

    /// How many things are unread in the app (0: none): Deskbar lights
    /// its row's dot (`com.canonical.Unity.LauncherEntry`'s count, for
    /// the app's desktop entry, as chat apps send it).
    pub fn badge(&self, count: u32) {
        let _ = self.to.send(Ask::Badge(count, None));
    }

    /// What waits in the app, each thing with where it is and how it's
    /// shown (`Waits`; empty: nothing): its count on its Deskbar row, and
    /// each listed in Notifications' "Waiting in apps" and Deskbar's
    /// Inbox, where a click goes to it (its `shows`, which the app takes
    /// as it takes a notification's).
    pub fn waiting(&self, waits: Vec<olo_protocol::notifications::Waits>) {
        let _ = self.to.send(Ask::Badge(u32::try_from(waits.len()).unwrap_or(u32::MAX), Some(waits)));
    }

    /// Waits until what was asked before this has been sent to the
    /// notifications service (`within` at most): a program about to end,
    /// whose last note would go with it unsent. Whether all of it was
    /// (since the last `sync`): false with no bus to send it on, or a
    /// service that refused it. It says nothing of what the user did with
    /// the notes: [`Notifier::delivered`] does.
    pub fn sync(&self, within: Duration) -> bool {
        let (done, sent) = mpsc::channel();
        self.to.send(Ask::Sync(done)).is_ok() && sent.recv_timeout(within).unwrap_or(false)
    }

    /// [`Notifier::sync`], and then, sent or not, waits until the app's
    /// events callback has returned from everything that was on its way
    /// to it (`within` in all, at most). For a program about to end: a
    /// click on its last note as it went is then the app's.
    ///
    /// Whether all of it was sent, and everything the service said before
    /// its answers was handed to the callback. With the bus gone before an
    /// answer, false: what it had said of notes that had their number is
    /// handed over all the same, and what it said of a number not yet
    /// given to one isn't, as nothing tells whose that was. False, once,
    /// where some was missed: there was more than is kept while a note is
    /// on its way, or no thread could be started to tell the app.
    ///
    /// With [`Notifier::new`] the callback posts each event to the app's
    /// looper: posted when this returns, its `message` perhaps still to
    /// run. The close of a note this program closed isn't waited for:
    /// Olo's service answers before the card goes. Never call this from
    /// within the events callback, which would wait for its own return.
    pub fn delivered(&self, within: Duration) -> bool {
        let until = Instant::now() + within;
        let sent = self.sync(within);
        let told = self.told.all_handed_over(until);
        sent && told
    }
}

/// Waits until there is a notifications service on the session's bus: for
/// a program that starts before it, with something to say once. False
/// where there is no bus, or it went. Only that ends the wait, so it is for
/// a thread of its own.
pub fn service_comes() -> bool {
    let wait = || -> zbus::Result<bool> {
        let bus = zbus::blocking::fdo::DBusProxy::new(&Connection::session()?)?;
        // (Listened to before it is asked, so none that comes between is
        // missed.)
        let mut owners = bus.receive_name_owner_changed_with_args(&[(0, NAME)])?;
        Ok(bus.name_has_owner(NAME.try_into()?)? || owners.any(|change| change.args().is_ok_and(|a| a.new_owner().is_some())))
    };
    wait().inspect_err(|e| tracing::info!("no notifications service: {e}")).unwrap_or(false)
}

/// Takes `desktop_entry`'s banners off the screen now, as if their time
/// had run out (they stay in the list as they were, unread, their
/// actions as they were), and returns once the screen no longer shows
/// them, `within` at most: whether they were (true with none there).
/// Whatever is about to take a picture of the screen, so that a banner
/// of its own isn't in it (Screenshot's, of the picture before, as each
/// new one comes). Only Olo's notifications do this; elsewhere nothing
/// is asked of them, and other apps' banners stay where they are (a
/// picture of one may be what's wanted). On a thread of its own: a
/// service that doesn't answer holds up nothing past `within`.
pub fn put_away(desktop_entry: &str, within: Duration) -> bool {
    put_away_via(session_stream, desktop_entry, within, false).is_some()
}

/// Keep this private bus connection open until the compositor has
/// delivered every frame requested by this capture.
#[must_use]
pub struct CaptureHold {
    _connection: Connection,
    socket: std::os::unix::net::UnixStream,
}

impl Drop for CaptureHold {
    fn drop(&mut self) {
        // The service observes this connection leaving the bus. The
        // caller doesn't wait for another reply after taking its frame.
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

/// Take the app's banners off screen. Older services can only hide
/// them for the short interval allowed by `PutAway`.
pub fn begin_capture(desktop_entry: &str, within: Duration) -> Option<CaptureHold> {
    put_away_via(session_stream, desktop_entry, within, true)
}

/// Call from the sharing worker after publishing its status, before
/// requesting a frame. An older desktop or one without a notification
/// service continues as before. A timeout or refusal stops the share.
pub fn before_sharing() -> Result<(), String> {
    wait_via(session_stream, Duration::from_millis(1500), Barrier::Sharing).map(drop)
}

enum Barrier {
    Banners { entry: String, hold: bool },
    Sharing,
}

/// [`put_away`], asked over the socket `connect` opens.
fn put_away_via(connect: impl FnOnce(Instant) -> std::io::Result<std::os::unix::net::UnixStream> + Send + 'static, desktop_entry: &str, within: Duration, hold: bool) -> Option<CaptureHold> {
    wait_via(connect, within, Barrier::Banners { entry: desktop_entry.to_owned(), hold }).ok().flatten()
}

fn wait_via(connect: impl FnOnce(Instant) -> std::io::Result<std::os::unix::net::UnixStream> + Send + 'static, within: Duration, barrier: Barrier) -> Result<Option<CaptureHold>, String> {
    let deadline = Instant::now().checked_add(within).ok_or("invalid notifications deadline")?;
    let (tx, rx) = mpsc::channel();
    // (Whether the caller has given up, and a hold on the socket.)
    let cut: Arc<Mutex<(bool, Option<std::os::unix::net::UnixStream>)>> = Arc::default();
    let theirs = cut.clone();
    std::thread::Builder::new()
        .name("notify-put-away".into())
        .spawn(move || {
            // The bus's socket opened here, and a hold on it left for the
            // caller: the whole of it (the bus's handshake, which comes
            // before any call's time runs, as well as the call) is cut off
            // when the caller gives up, and the thread and its socket go then
            // too, never waiting on a bus that took the socket and said nothing.
            let connected = connect(deadline);
            if let Err(error) = &connected
                && matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)
            {
                let _ = tx.send(Ok(None));
                return;
            }
            let asked = connected.and_then(|s| {
                let mut cut = theirs.lock().unwrap();
                if cut.0 {
                    return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "given up on"));
                }
                cut.1 = Some(s.try_clone()?);
                Ok(s)
            });
            let asked = asked
                .map_err(zbus::Error::from)
                .and_then(|s| zbus::blocking::connection::Builder::async_io_unix_stream(s).method_timeout(deadline.saturating_duration_since(Instant::now())).build())
                .and_then(|c| {
                    use olo_protocol::notifications::{CONTROL, CONTROL_PATH};
                    let answer = match barrier {
                        Barrier::Sharing => match c.call_method(Some(NAME), CONTROL_PATH, Some(CONTROL), "BeforeSharing", &()) {
                            Err(e) if no_such_peer(&e) => return Ok(None),
                            Err(zbus::Error::MethodError(name, ..))
                                if matches!(name.as_str(), "org.freedesktop.DBus.Error.UnknownMethod" | "org.freedesktop.DBus.Error.UnknownInterface" | "org.freedesktop.DBus.Error.UnknownObject") =>
                            {
                                return Ok(None);
                            }
                            result => result?,
                        },
                        Barrier::Banners { entry, hold } => {
                            let call = |method: &str| c.call_method(Some(NAME), CONTROL_PATH, Some(CONTROL), method, &(entry.as_str(),));
                            match call(if hold { "BeginCapture" } else { "PutAway" }) {
                                Err(zbus::Error::MethodError(name, ..)) if hold && name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod" => call("PutAway")?,
                                result => result?,
                            }
                        }
                    };
                    answer.body().deserialize::<()>()?;
                    Ok(Some(c))
                });
            let _ = tx.send(asked.map_err(|e| format!("notifications: {e}")));
        })
        .map_err(|e| e.to_string())?;
    let answered = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| Err("notifications did not confirm that the banners were hidden".to_owned()));
    let mut cut = cut.lock().unwrap();
    cut.0 = true;
    match (answered, cut.1.take()) {
        (Ok(Some(connection)), Some(socket)) => Ok(Some(CaptureHold { _connection: connection, socket })),
        (result, socket) => {
            if let Some(socket) = socket {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
            result.map(|_| None)
        }
    }
}

/// The session bus's socket, connected: a path's, or an abstract one's,
/// as its address says (the only kinds Olo's session has).
fn session_stream(deadline: Instant) -> std::io::Result<std::os::unix::net::UnixStream> {
    use olo_protocol::UnixDeadlineStream;
    use zbus::address::transport::{Transport, UnixSocket};
    let unsupported = || std::io::Error::new(std::io::ErrorKind::Unsupported, "the session bus isn't at a unix socket");
    let address = zbus::Address::session().map_err(|_| unsupported())?;
    let Transport::Unix(unix) = address.transport() else { return Err(unsupported()) };
    let stream = match unix.path() {
        UnixSocket::File(path) => UnixDeadlineStream::connect_until(path, deadline)?,
        UnixSocket::Abstract(name) => UnixDeadlineStream::connect_abstract_until(name.as_encoded_bytes(), deadline)?,
        _ => return Err(unsupported()),
    }
    .into_stream();
    stream.set_write_timeout(None)?;
    Ok(stream)
}

/// Ours ↔ the service's ids, both ways; and who the service is.
#[derive(Default)]
struct Ids {
    server: HashMap<NoteId, u32>,
    ours: HashMap<u32, NoteId>,
    tokens: HashMap<u32, String>,
    /// The service's connection (its unique name): the one that answered
    /// the last note sent. Only its signals are its: anyone on the bus
    /// may send one that says it's an action on a note of ours.
    service: Option<String>,
    /// While a note is on its way, the number it had (0: a new note). The
    /// service may send its signals for the note (a click as it shows, its
    /// close) before its answer, the note's number there, reaches the app.
    sending: Option<u32>,
    /// What was read while a note was on its way and is still to be told,
    /// in the order read: the app is told once the note has its number.
    early: Vec<Early>,
    /// How many of `early` were about no note of ours as they were read
    /// ([`EARLY_KEPT`] at most).
    unknown: usize,
}

/// How far the app has been told what the user did: the events queued
/// for its callback, and those it has returned from.
#[derive(Default)]
struct Told {
    updates: Mutex<HashMap<NoteId, usize>>,
    count: Mutex<Count>,
    changed: Condvar,
    #[cfg(test)]
    seams: tests_seam::Seams,
}

#[derive(Default)]
struct Count {
    queued: u64,
    handed_over: u64,
    /// The callback's thread has ended (a callback that panicked ends
    /// it): nothing more will be handed over.
    gone: bool,
    /// Something the service said may never reach the callback, since
    /// that was last asked.
    missed: bool,
}

impl Told {
    /// Waits, until `until` at most, for the callback to have returned
    /// from every event queued for it so far: whether it has, and nothing
    /// was missed since this was last asked.
    fn all_handed_over(&self, until: Instant) -> bool {
        let mut count = self.count.lock().unwrap();
        let missed = std::mem::take(&mut count.missed);
        let queued = count.queued;
        #[cfg(test)]
        if count.handed_over < queued {
            self.seams.step(tests_seam::Step::Telling);
        }
        while count.handed_over < queued {
            let left = until.saturating_duration_since(Instant::now());
            if count.gone || left.is_zero() {
                return false;
            }
            count = self.changed.wait_timeout(count, left).unwrap().0;
        }
        !missed
    }

    /// Something the service said may never reach the callback.
    fn miss(&self) {
        self.count.lock().unwrap().missed = true;
    }
}

/// The app's events, handed to its callback on a thread of the
/// notifier's (started with the first), in the order they were queued:
/// no lock is held while the app's code runs, and nothing waits for it
/// but [`Notifier::delivered`]. One for a notifier, whatever connection
/// its listeners read: it ends, and lets go of the callback, once the
/// notifier and every listener have gone.
struct Delivery {
    events: Events,
    told: Arc<Told>,
    callbacks: Mutex<Callbacks>,
}

#[derive(Default)]
struct Callbacks {
    to: Option<mpsc::Sender<NoteEvent>>,
    /// A close waiting on an update and the events that came after it.
    held: VecDeque<NoteEvent>,
}

impl Delivery {
    fn new(events: Events) -> Arc<Delivery> {
        Arc::new(Delivery { events, told: Arc::default(), callbacks: Mutex::default() })
    }

    fn waiting(&self, event: &NoteEvent) -> bool {
        matches!(event, NoteEvent::Closed { id } if self.told.updates.lock().unwrap().contains_key(id))
    }

    /// An update succeeded or failed. A new card supersedes the close
    /// of the old one. If every update failed, tell the app it closed.
    fn shown(&self, id: NoteId, sent: bool) {
        let mut callbacks = self.callbacks.lock().unwrap();
        {
            let mut updates = self.told.updates.lock().unwrap();
            if let Some(count) = updates.get_mut(&id) {
                *count -= 1;
                if *count == 0 {
                    updates.remove(&id);
                }
            }
        }
        if sent {
            callbacks.held.retain(|e| !matches!(e, NoteEvent::Closed { id: closed } if *closed == id));
        }
        while let Some(event) = callbacks.held.pop_front() {
            if self.waiting(&event) {
                callbacks.held.push_front(event);
                break;
            }
            self.enqueue(&mut callbacks.to, event);
        }
    }

    /// Queues `event` for the app's callback. (Pushed under the ids'
    /// lock, by the listener and the sender alike: the queue's order is
    /// the order they were decided in.)
    fn push(&self, event: NoteEvent) {
        let mut callbacks = self.callbacks.lock().unwrap();
        if !callbacks.held.is_empty() || self.waiting(&event) {
            callbacks.held.push_back(event);
        } else {
            self.enqueue(&mut callbacks.to, event);
        }
    }

    fn enqueue(&self, to: &mut Option<mpsc::Sender<NoteEvent>>, event: NoteEvent) {
        if to.is_none() {
            let (tx, rx) = mpsc::channel::<NoteEvent>();
            let (events, told) = (self.events.clone(), self.told.clone());
            let spawned = std::thread::Builder::new().name("notify-deliver".into()).spawn(move || {
                // (However it ends, a wait for it ends too.)
                struct Gone(Arc<Told>);
                impl Drop for Gone {
                    fn drop(&mut self) {
                        self.0.count.lock().unwrap().gone = true;
                        self.0.changed.notify_all();
                    }
                }
                let _gone = Gone(told.clone());
                for event in rx {
                    events(event);
                    told.count.lock().unwrap().handed_over += 1;
                    told.changed.notify_all();
                }
            });
            match spawned {
                Ok(_) => *to = Some(tx),
                Err(e) => {
                    tracing::warn!("notifications: no thread to tell the app what the user did: {e}");
                    self.told.miss();
                    return;
                }
            }
        }
        // (Counted before it can be handed over.)
        self.told.count.lock().unwrap().queued += 1;
        if let Some(to) = to.as_ref() {
            let _ = to.send(event);
        }
    }
}

/// What is kept until a note on its way has its number.
enum Early {
    /// What the user did with a note of ours, read behind something kept.
    Event(NoteEvent),
    /// A close of the note on its way, by the number and service it had:
    /// of the card its update replaces, or of the note.
    Closed { service: Option<String>, server: u32 },
    /// A signal about no note of ours yet.
    Signal { sender: Option<String>, server: u32, signal: Signal },
}

/// What a signal of the service's says of its note `server`.
enum Signal {
    Token(String),
    Action(String),
    Replied(String),
    Closed,
}

/// The most signals about no note of ours yet kept while a note is on
/// its way: a service sends a few for a note, and one past this is
/// missed. (One about a note of ours is always kept.)
const EARLY_KEPT: usize = 64;

impl Ids {
    /// Note `id`'s number at the service, and that service's connection (0
    /// and None: not sent, or forgotten).
    fn known(&self, id: NoteId) -> (u32, Option<String>) {
        (self.server.get(&id).copied().unwrap_or(0), self.service.clone())
    }

    /// Note `id` sent, and `server` the service's number for it now. A
    /// number it had before is no longer anything's here: the service
    /// gave a new one where the one before was closing.
    fn sent(&mut self, id: NoteId, server: u32) {
        if let Some(old) = self.server.insert(id, server)
            && old != server
        {
            if self.ours.get(&old) == Some(&id) {
                self.ours.remove(&old);
            }
            self.tokens.remove(&old);
        }
        self.ours.insert(server, id);
    }

    /// The service closed its note `server`: ours, if that is the
    /// number of one of ours now. A close of a number our note no longer
    /// has closes nothing.
    fn closed(&mut self, server: u32) -> Option<NoteId> {
        let id = self.ours.remove(&server)?;
        self.tokens.remove(&server);
        if self.server.get(&id) != Some(&server) {
            return None;
        }
        self.server.remove(&id);
        Some(id)
    }

    /// `service` answered a note just sent: if it's another than before
    /// (the service started again), the ids of the one before are no
    /// longer anything's.
    fn answered_by(&mut self, service: Option<String>) {
        if service != self.service {
            self.server.clear();
            self.ours.clear();
            self.tokens.clear();
            self.service = service;
        }
    }

    /// Whether a signal from `sender` is the service's.
    fn is_service(&self, sender: Option<&str>) -> bool {
        sender.is_some() && sender == self.service.as_deref()
    }

    /// The service's `signal` of its note `server`, for the app: none
    /// where it isn't a note of ours, or says nothing to the app yet (an
    /// activation token waits for the click it comes with).
    fn signal(&mut self, server: u32, signal: Signal) -> Option<NoteEvent> {
        match signal {
            Signal::Token(token) => {
                if self.ours.contains_key(&server) {
                    self.tokens.insert(server, token);
                }
                None
            }
            Signal::Action(key) => Some(NoteEvent::Action { id: *self.ours.get(&server)?, key, token: self.tokens.remove(&server) }),
            Signal::Replied(text) => Some(NoteEvent::Replied { id: *self.ours.get(&server)?, text }),
            Signal::Closed => Some(NoteEvent::Closed { id: self.closed(server)? }),
        }
    }

    /// Note `id`, on its way, was `sent` (the service that has it now, and
    /// its number there), or wasn't: what was kept meanwhile, for the app,
    /// in the order read. A signal still about no note of ours is dropped.
    fn settled(&mut self, id: NoteId, sent: Option<&(Option<String>, u32)>) -> Vec<NoteEvent> {
        if let Some((service, server)) = sent {
            self.answered_by(service.clone());
            self.sent(id, *server);
        }
        self.sending = None;
        self.unknown = 0;
        let early = std::mem::take(&mut self.early);
        let mut closed = false;
        let told = early.into_iter().filter_map(|early| match early {
            Early::Event(event) => Some(event),
            // (The card replaced went, and the note has another.)
            Early::Closed { service, server } if sent.is_some_and(|(by, number)| (by, *number) != (&service, server)) => None,
            // (The note itself, told once. Its number may be forgotten
            // already, its service gone.)
            Early::Closed { server, .. } => {
                self.closed(server);
                (!std::mem::replace(&mut closed, true)).then_some(NoteEvent::Closed { id })
            }
            Early::Signal { sender, server, signal } if self.is_service(sender.as_deref()) => self.signal(server, signal),
            Early::Signal { .. } => None,
        });
        told.collect()
    }
}

/// The service's markup is not wanted for plain text.
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The Notify call's arguments for `note`.
fn args(note: &Note, entry: &str) -> (String, Vec<String>, HashMap<&'static str, zbus::zvariant::Value<'static>>, i32) {
    use zbus::zvariant::Value;
    let mut hints: HashMap<&'static str, Value<'static>> = HashMap::new();
    hints.insert("desktop-entry", Value::from(entry.to_owned()));
    if let Some(output) = &note.output {
        hints.insert(hint::OUTPUT, Value::from(output.clone()));
    }
    let (kind, urgency) = match note.kind {
        NoteKind::Information => ("information", 1u8),
        NoteKind::Important => ("important", 1),
        NoteKind::Error => ("error", 2),
        NoteKind::Progress => ("progress", 1),
    };
    hints.insert(hint::TYPE, Value::from(kind));
    hints.insert("urgency", Value::from(urgency));
    if let Some(p) = note.progress {
        hints.insert("value", Value::from((p.clamp(0.0, 1.0) * 100.0).round() as i32));
    }
    if note.transient {
        hints.insert("transient", Value::from(true));
    }
    // (A button chosen leaves it up too: its sender says when it goes.)
    if note.no_close {
        hints.insert(hint::NO_CLOSE, Value::from(true));
        hints.insert("resident", Value::from(true));
    }
    if note.silent || matches!(note.cue, Some((_, 0))) {
        hints.insert("suppress-sound", Value::from(true));
    } else if let Some((name, volume)) = &note.cue {
        hints.insert("sound-name", Value::from(name.clone()));
        hints.insert(hint::SOUND_VOLUME, Value::from((*volume).min(100)));
    }
    let look = &note.look;
    if let Some([r, g, b]) = look.accent {
        hints.insert(hint::ACCENT, Value::from(format!("#{r:02x}{g:02x}{b:02x}")));
    }
    for (key, text) in [(hint::SUBTITLE, &look.subtitle), (hint::BADGE, &look.badge), (hint::IMAGE, &look.image), (hint::SOURCE, &look.source), (hint::FILE, &look.file), (hint::APART, &look.apart)] {
        if let Some(t) = text {
            hints.insert(key, Value::from(t.clone()));
        }
    }
    if !look.fields.is_empty() {
        hints.insert(hint::FIELDS, Value::from(look.fields.clone()));
    }
    if look.style != NoteStyle::Standard {
        hints.insert(hint::STYLE, Value::from(look.style.name()));
    }
    if look.size != CardSize::Auto {
        hints.insert(hint::SIZE, Value::from(look.size.name()));
    }
    if let Some(s) = look.length {
        hints.insert(hint::LENGTH, Value::from(s));
    }
    if let Some(id) = look.file_id.filter(|_| look.file.is_some()) {
        hints.insert(hint::FILE_ID, Value::from(id.to_string()));
    }
    if look.shown_only {
        hints.insert(hint::SHOWN_ONLY, Value::from(true));
    }
    if look.answers {
        hints.insert(hint::ANSWERS, Value::from(true));
    }
    if look.live_target {
        hints.insert(hint::LIVE_TARGET, Value::from(true));
    }
    if !note.shows.is_empty() {
        hints.insert(hint::SHOW, Value::from(note.shows.clone()));
    }
    if !note.runs.is_empty() {
        let runs: HashMap<String, Vec<String>> = note.runs.iter().cloned().collect();
        hints.insert(hint::RUNS, Value::from(runs));
    }
    let mut actions: Vec<String> = note.actions.iter().flat_map(|(k, l)| [k.clone(), l.clone()]).collect();
    if let Some(placeholder) = &note.reply {
        actions.extend(["inline-reply".to_owned(), "Reply".to_owned()]);
        hints.insert("x-kde-reply-placeholder-text", Value::from(placeholder.clone()));
    }
    (escape(&note.body), actions, hints, if note.sticky || note.kind == NoteKind::Error { 0 } else { -1 })
}

type Events = Arc<dyn Fn(NoteEvent) + Send + Sync>;

fn run(from: mpsc::Receiver<Ask>, delivery: Arc<Delivery>, app: String, entry: String) {
    serve(from, delivery, app, entry, Connection::session);
}

/// Tests supply a private bus connection or a connection error.
fn serve(from: mpsc::Receiver<Ask>, delivery: Arc<Delivery>, app: String, entry: String, connect: impl Fn() -> zbus::Result<Connection>) {
    let mut subscription: Option<Arc<Subscription>> = None;
    let icon = crate::apps::OUR_APPS.iter().find(|(bin, _, _)| *bin == entry).map(|(_, _, icon)| icon.to_string()).unwrap_or_default();
    // Whether something asked since the last `sync` wasn't sent.
    let mut unsent = false;
    for ask in from {
        // (Everything before it sent, or not sendable: said either way,
        // the asker's wait ending.)
        if let Ask::Sync(done) = ask {
            let _ = done.send(!std::mem::take(&mut unsent));
            continue;
        }
        if subscription.as_ref().is_none_or(|s| s.stopped.load(Ordering::Relaxed) || s.conn.is_closed()) {
            subscription = connect()
                .inspect_err(|e| tracing::info!("no session bus for notifications: {e}"))
                .ok()
                .and_then(|conn| Subscription::start(conn, delivery.clone()).inspect_err(|e| tracing::warn!("could not listen for notification actions: {e}")).ok());
        }
        let Some(s) = &subscription else {
            if let Ask::Show(id, ..) = ask {
                delivery.shown(id, false);
            }
            unsent = true;
            continue;
        };
        let ids = &s.ids;
        let r = match ask {
            Ask::Sync(_) => Ok(()),
            Ask::Cue(name, volume) => {
                let controls = (olo_protocol::notifications::CONTROL_PATH, olo_protocol::notifications::CONTROL);
                s.ask(NAME, controls, "PlayCue", &(app.as_str(), name.as_str(), volume)).map(|_| ())
            }
            Ask::Show(id, note, needs_hold) => {
                let capture_peer = if needs_hold {
                    // Address Notify to the very connection that advertised
                    // the hold, even if another service takes its name.
                    let peer = s.ask(NAME, SERVICE, "GetCapabilities", &()).ok().and_then(|r| {
                        let capabilities = r.body().deserialize::<Vec<String>>().ok()?;
                        if !capabilities.iter().any(|c| c == olo_protocol::notifications::CAPTURE_HOLD) {
                            return None;
                        }
                        r.header().sender().map(|n| n.to_string())
                    });
                    if peer.is_none() {
                        delivery.shown(id, false);
                        continue;
                    }
                    peer
                } else {
                    None
                };
                // An update goes to the service that has the note, by its
                // own connection: one started again since knows nothing of
                // its number (another app's note may have it now). Gone, the
                // note is sent anew, to whichever service there is.
                // (Its number read and the note on its way at once: a close
                // of that number between the two would be told as the
                // note's, with its update about to show.)
                let (replaces, service) = {
                    let mut ids = ids.lock().unwrap();
                    let known = ids.known(id);
                    ids.sending = Some(known.0);
                    known
                };
                #[cfg(test)]
                s.delivery.told.seams.at(&tests_seam::Point::Chosen);
                let (body, actions, hints, timeout) = args(&note, &entry);
                let note_icon = note.icon.clone().unwrap_or_else(|| icon.clone());
                let notify = |to: &str, replaces: u32| {
                    s.ask(to, SERVICE, "Notify", &(app.as_str(), replaces, note_icon.as_str(), note.summary.as_str(), body.as_str(), actions.clone(), hints.clone(), timeout))
                };
                let answer = match &service {
                    Some(to) if replaces != 0 => match notify(to, replaces) {
                        Err(e) if no_such_peer(&e) => {
                            ids.lock().unwrap().answered_by(None);
                            notify(NAME, 0)
                        }
                        other => other,
                    },
                    _ => notify(capture_peer.as_deref().unwrap_or(NAME), 0),
                };
                #[cfg(test)]
                s.delivery.told.seams.at(&tests_seam::Point::Answered);
                let sent = answer.and_then(|r| Ok((r.header().sender().map(|s| s.to_string()), r.body().deserialize::<u32>()?)));
                // (Its number known, or nothing sent: what was kept
                // meanwhile reaches the app before any read after.)
                let mut ids = ids.lock().unwrap();
                s.delivery.shown(id, sent.is_ok());
                for event in ids.settled(id, sent.as_ref().ok()) {
                    s.delivery.push(event);
                }
                drop(ids);
                sent.map(|_| ())
            }
            // (The map let go before the call: the signals' thread uses it.
            // To the service that has the note: another's numbers aren't
            // this note's; gone, there's nothing to close.)
            Ask::Close(id) => match known(ids, id) {
                (server, Some(to)) if server != 0 => forget_if_gone(ids, s.ask(&to, SERVICE, "CloseNotification", &(server,)).map(|_| ())),
                _ => Ok(()),
            },
            Ask::Seen(id) => match known(ids, id) {
                (server, Some(to)) if server != 0 => {
                    // (Read first: closed, it's no longer open at its app,
                    // but stays in the history, and must be read there.
                    // Closed all the same by a service that isn't Olo's,
                    // which refuses the first.)
                    let _ = s.ask(&to, (olo_protocol::notifications::CONTROL_PATH, olo_protocol::notifications::CONTROL), "SetRead", &(server, true));
                    forget_if_gone(ids, s.ask(&to, SERVICE, "CloseNotification", &(server,)).map(|_| ()))
                }
                _ => Ok(()),
            },
            Ask::Badge(count, waits) => {
                use zbus::zvariant::Value;
                let mut props: HashMap<&str, Value> = HashMap::new();
                props.insert("count", Value::from(count as i64));
                props.insert("count-visible", Value::from(count > 0));
                if let Some(w) = waits {
                    props.insert(olo_protocol::notifications::WAITS_PROPERTY, Value::from(serde_json::to_string(&w).unwrap_or_default()));
                }
                let uri = format!("application://{entry}.desktop");
                s.emit("/com/canonical/unity/launcherentry/olo", "com.canonical.Unity.LauncherEntry", "Update", &(uri.as_str(), props))
            }
        };
        if let Err(e) = r {
            // (A refusal leaves the bus and subscription usable. One that
            // went is stopped, and the next request gets fresh ids too.)
            unsent = true;
            tracing::info!("notifications: {e}");
        }
    }
    if let Some(s) = subscription {
        s.stop(None);
    }
}

/// [`Ids::known`], the lock let go.
fn known(ids: &Mutex<Ids>, id: NoteId) -> (u32, Option<String>) {
    ids.lock().unwrap().known(id)
}

/// Whether `error` says the connection a call was addressed to isn't on
/// the bus (the service that had a note has gone: started again, or
/// stopped).
fn no_such_peer(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::FDO(e) => matches!(**e, zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)),
        zbus::Error::MethodError(name, ..) => matches!(name.as_str(), "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner"),
        _ => false,
    }
}

/// `r`, a call to the service that had a note; if it has gone, its
/// numbers are forgotten (they're nothing's now) and that's no error.
fn forget_if_gone(ids: &Mutex<Ids>, r: zbus::Result<()>) -> zbus::Result<()> {
    match r {
        Err(e) if no_such_peer(&e) => {
            ids.lock().unwrap().answered_by(None);
            Ok(())
        }
        other => other,
    }
}

/// One dedicated connection per notifier. The bus owns its match until
/// disconnect. A rule on the iterator would make zbus send RemoveMatch
/// after close woke the reader, when the socket can no longer carry it.
struct Subscription {
    conn: Connection,
    ids: Mutex<Ids>,
    /// Where the app's events go.
    delivery: Arc<Delivery>,
    /// What the listener has for the sender.
    read: Mutex<Read>,
    read_more: Condvar,
    stopped: AtomicBool,
}

/// What a listener hands its sender. It reads all that comes over the
/// connection, in the order sent, the answers to the sender's calls among
/// it, so whoever has an answer from it knows that it has dealt with every
/// signal the service sent before.
#[derive(Default)]
struct Read {
    /// The call the sender waits on, by its serial number.
    asked: Option<NonZeroU32>,
    /// That call's answer, given or refused.
    answer: Option<zbus::Message>,
    /// The listener has read all it will.
    ended: bool,
}

impl Subscription {
    fn start(conn: Connection, delivery: Arc<Delivery>) -> zbus::Result<Arc<Self>> {
        let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(NAME)?.path(PATH)?.build();
        zbus::blocking::fdo::DBusProxy::new(&conn)?.add_match_rule(rule.clone())?;
        let messages = zbus::blocking::MessageIterator::from(&conn);
        let subscription = Arc::new(Self { conn, ids: Mutex::default(), delivery, read: Mutex::default(), read_more: Condvar::new(), stopped: AtomicBool::new(false) });
        let reader = subscription.clone();
        std::thread::Builder::new().name("notify-events".into()).spawn(move || {
            // (However it ends, its connection is done with, and a wait
            // for it ends too.)
            struct Ended(Arc<Subscription>);
            impl Drop for Ended {
                fn drop(&mut self) {
                    self.0.stop(None);
                    self.0.read.lock().unwrap().ended = true;
                    self.0.read_more.notify_all();
                }
            }
            let ended = Ended(reader);
            let reader = &ended.0;
            for message in messages {
                let msg = match message {
                    Ok(msg) => msg,
                    // (Behind all that was read before the connection went.)
                    Err(e) => {
                        reader.stop(Some(&e));
                        break;
                    }
                };
                #[cfg(test)]
                if let Some(sender) = msg.header().sender() {
                    reader.delivery.told.seams.at(&tests_seam::Point::Message(sender.to_string()));
                }
                // Direct messages and method replies also reach this
                // iterator. Apply the same filter before checking the sender.
                if rule.matches(&msg).unwrap_or(false) {
                    reader.event(&msg);
                }
                reader.answered(msg);
            }
        })?;
        Ok(subscription)
    }

    /// The listener has dealt with `msg`: the sender's, if it is the
    /// answer that the sender waits for.
    fn answered(&self, msg: zbus::Message) {
        use zbus::message::Type;
        if !matches!(msg.message_type(), Type::MethodReturn | Type::Error) {
            return;
        }
        let mut read = self.read.lock().unwrap();
        if read.asked.is_some() && msg.header().reply_serial() == read.asked {
            read.asked = None;
            read.answer = Some(msg);
            self.read_more.notify_all();
        }
    }

    /// Calls `method` of the service, `at` its path and interface, and
    /// waits for the answer from the listener: every signal the service
    /// sent before it is then on its way to the app, or kept. The same of
    /// all that was read where the connection went before an answer.
    fn ask(&self, service: &str, at: (&str, &str), method: &str, args: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> zbus::Result<zbus::Message> {
        let call = self.signed(zbus::Message::method_call(at.0, method)?.destination(service)?.interface(at.1)?)?.build(args)?;
        // (Waited on before it goes: the listener may have its answer
        // before `send` returns.)
        self.read.lock().unwrap().asked = Some(call.primary_header().serial_num());
        self.send(&call)?;
        let answer = self.listened(|read| match read.answer.take() {
            Some(answer) => Some(Ok(answer)),
            None => read.ended.then(|| Err(zbus::Error::Failure(format!("the bus went before an answer to {method}")))),
        })?;
        if answer.message_type() == zbus::message::Type::Error { Err(answer.into()) } else { Ok(answer) }
    }

    /// Sends a signal of this program's, to whoever listens.
    fn emit(&self, path: &str, interface: &str, signal: &str, args: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> zbus::Result<()> {
        self.send(&self.signed(zbus::Message::signal(path, interface, signal)?)?.build(args)?)
    }

    /// `message`, with this connection's name on the bus as its sender.
    fn signed<'a>(&'a self, message: zbus::message::Builder<'a>) -> zbus::Result<zbus::message::Builder<'a>> {
        match self.conn.unique_name() {
            Some(name) => message.sender(name),
            None => Ok(message),
        }
    }

    /// Sends `message`. A connection it can't be sent on is done with:
    /// stopped, and the listener has read all that came over it before.
    fn send(&self, message: &zbus::Message) -> zbus::Result<()> {
        self.conn.send(message).inspect_err(|e| {
            self.stop(Some(e));
            self.listened(|read| read.ended.then(|| read.asked = None));
        })
    }

    /// Waits until the listener has what `found` looks for. Whatever that
    /// is, it has it once it has ended: it waits on nothing but the bus
    /// and a few short locks, and [`stop`](Self::stop) ends it.
    fn listened<T>(&self, found: impl Fn(&mut Read) -> Option<T>) -> T {
        let mut read = self.read.lock().unwrap();
        loop {
            if let Some(found) = found(&mut read) {
                return found;
            }
            #[cfg(test)]
            self.delivery.told.seams.step(tests_seam::Step::Waiting);
            read = self.read_more.wait(read).unwrap();
        }
    }

    // Either the last notifier went away or the socket failed. Closing
    // wakes an idle reader and lets the bus discard the rule even if the
    // app is still handling a previous action.
    fn stop(&self, failure: Option<&zbus::Error>) {
        if self.stopped.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Some(e) = failure {
            tracing::warn!("notifications lost the bus connection: {e}");
        }
        if let Err(e) = self.conn.clone().close() {
            tracing::warn!("closing the notification bus connection: {e}");
        }
    }

    /// The service's signal `msg`: queued for the app if it is about a
    /// note of ours, or kept while a note is on its way.
    ///
    /// What the user did with a note of ours is that note's as it is read:
    /// the number may be nobody's once the note on its way is answered. It
    /// goes behind what is kept, and straight to the app where nothing is,
    /// however long the service takes to answer. Only a close of the very
    /// note on its way waits for the answer, which says whether it was of
    /// the note's update or of the number it had before.
    fn event(&self, msg: &zbus::Message) {
        let header = msg.header();
        let Some(member) = header.member() else { return };
        let read = match member.as_str() {
            "ActivationToken" => msg.body().deserialize::<(u32, String)>().ok().map(|(server, token)| (server, Signal::Token(token))),
            "ActionInvoked" => msg.body().deserialize::<(u32, String)>().ok().map(|(server, key)| (server, Signal::Action(key))),
            "NotificationReplied" => msg.body().deserialize::<(u32, String)>().ok().map(|(server, text)| (server, Signal::Replied(text))),
            "NotificationClosed" => msg.body().deserialize::<(u32, u32)>().ok().map(|(server, _)| (server, Signal::Closed)),
            _ => None,
        };
        let Some((server, signal)) = read else { return };
        let sender = header.sender().map(|s| s.as_str());
        let mut ids = self.ids.lock().unwrap();
        if ids.is_service(sender) && ids.ours.contains_key(&server) {
            if matches!(signal, Signal::Closed) && ids.sending == Some(server) {
                let service = ids.service.clone();
                ids.early.push(Early::Closed { service, server });
            } else if let Some(event) = ids.signal(server, signal) {
                if ids.early.is_empty() {
                    self.delivery.push(event);
                } else {
                    ids.early.push(Early::Event(event));
                }
            }
            return;
        }
        // (About no note of ours, with none on its way that it may be.)
        if ids.sending.is_none() {
            return;
        }
        if ids.unknown == EARLY_KEPT {
            self.delivery.told.miss();
            return;
        }
        ids.unknown += 1;
        ids.early.push(Early::Signal { sender: sender.map(str::to_owned), server, signal });
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod bus;

/// What a test sees of the listener and the sender, and holds.
#[cfg(test)]
mod tests_seam {
    use std::sync::{Mutex, mpsc};

    /// Ends a hold a test never let go of.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    /// Where a test can hold one of a notifier's threads.
    #[derive(PartialEq)]
    pub enum Point {
        /// The listener, at the next message from the sender named, with
        /// every message before it handled.
        Message(String),
        /// The sender, with the number of the note it is about to update
        /// read, before the update is sent.
        Chosen,
        /// The sender, with the service's answer to a note read by the
        /// listener too, before the note has its number.
        Answered,
    }

    /// A thread held at a [`Point`]: `reached` hears that it is there, and
    /// it goes on once `go` is told, or dropped.
    pub struct Held {
        pub reached: mpsc::Receiver<()>,
        pub go: mpsc::Sender<()>,
    }

    /// What a test hears of a program waiting for its notes, in the order
    /// it happened.
    #[derive(Debug, PartialEq)]
    pub enum Step {
        /// The sender waits for its listener: for an answer, or to have
        /// read all there was once the bus went.
        Waiting,
        /// The program waits for its callback to have returned.
        Telling,
        /// The program's wait ended, and what it was told.
        Delivered(bool),
    }

    /// The other end of a [`Held`]: the thread that comes to `point` says
    /// so to `there`, and waits for `told`.
    struct Hold {
        point: Point,
        there: mpsc::Sender<()>,
        told: mpsc::Receiver<()>,
    }

    /// One notifier's holds, and who hears its steps.
    #[derive(Default)]
    pub struct Seams {
        holds: Mutex<Vec<Hold>>,
        steps: Mutex<Option<mpsc::Sender<Step>>>,
    }

    impl Seams {
        /// The next thread to come to `point` held there.
        pub fn hold(&self, point: Point) -> Held {
            let (there, reached) = mpsc::channel();
            let (go, told) = mpsc::channel();
            self.holds.lock().unwrap().push(Hold { point, there, told });
            Held { reached, go }
        }

        /// A thread is at `point`.
        pub fn at(&self, point: &Point) {
            let held = {
                let mut holds = self.holds.lock().unwrap();
                holds.iter().position(|held| held.point == *point).map(|n| holds.remove(n))
            };
            if let Some(held) = held {
                let _ = held.there.send(());
                let _ = held.told.recv_timeout(HANG_GUARD);
            }
        }

        /// The steps from here on, and a way to add the test's own.
        pub fn steps(&self) -> (mpsc::Sender<Step>, mpsc::Receiver<Step>) {
            let (to, steps) = mpsc::channel();
            *self.steps.lock().unwrap() = Some(to.clone());
            (to, steps)
        }

        pub fn step(&self, step: Step) {
            if let Some(to) = self.steps.lock().unwrap().as_ref() {
                let _ = to.send(step);
            }
        }
    }
}
