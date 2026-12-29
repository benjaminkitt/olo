//! The keyring's prompts, asked by us. gnome-keyring-daemon asks for the
//! login keyring's password (to unlock it, or to make a new one) through
//! a "system prompter" on the session bus, `org.gnome.keyring.SystemPrompter`,
//! which D-Bus would otherwise start as GTK's gcr-prompter. An Olo
//! session's agent has that name itself ([`Prompter::serve`]), so the
//! question comes up as an Olo window. While the agent doesn't have it
//! (starting, restarting, stopped), D-Bus starts `olo-polkit-agent
//! --activated` for it ([`wait_for_agent`]; olo-session's graphical.rs
//! says so to the bus), and what was asked waits for the agent.
//!
//! The protocol is gcr's (gcr-system-prompter.c, gcr-secret-exchange.c):
//!
//! 1. The daemon calls `BeginPrompting(callback)`. One prompt is shown at
//!    a time; the rest wait their turn. When it's this one's turn we call
//!    the daemon back, `PromptReady("", {}, exchange)`, the exchange
//!    carrying our Diffie-Hellman public key.
//! 2. The daemon calls `PerformPrompt(callback, "password" | "confirm",
//!    properties, exchange)` with what to show and its public key: we
//!    show it ([`Event::Show`]).
//! 3. The answer goes back in `PromptReady("yes" | "no", properties,
//!    exchange)`, a password encrypted in the exchange (DH over the 1536-bit
//!    IKE group, HKDF-SHA256 to an AES-128 key, CBC with PKCS#7 padding),
//!    so it never crosses the bus in the clear. A wrong password brings
//!    another `PerformPrompt` with a `warning`.
//! 4. `StopPrompting(callback)` ends it: we close the window and call
//!    `PromptDone()`. If the daemon goes away the window closes too.

use olo_sync::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use num_bigint::BigUint;
use zbus::{Connection, names::BusName, zvariant::OwnedValue};

use crate::Result;

pub const SYSTEM_NAME: &str = "org.gnome.keyring.SystemPrompter";
pub const PRIVATE_NAME: &str = "org.gnome.keyring.PrivatePrompter";
const PATH: &str = "/org/gnome/keyring/Prompter";
const IFACE: &str = "org.gnome.keyring.internal.Prompter";
const CALLBACK: &str = "org.gnome.keyring.internal.Prompter.Callback";
const PROTOCOL: &str = "sx-aes-1";
/// Post-quantum secret exchange protocol negotiated automatically between
/// Olo's own `olo-secrets` and `olo-polkit-agent` (FIPS 203 ML-KEM-1024 +
/// HKDF-SHA-384 + 256-bit XChaCha20-Poly1305), with seamless fallback to
/// gcr's `sx-aes-1` for external `gnome-keyring-daemon` / `gcr-prompter`.
const PQ_PROTOCOL: &str = "sx-mlkem1024-1";
const PQ_DOMAIN: &[u8] = b"olo-keyring-prompt-mlkem1024-v1";
const OLO_CALLBACK_PREFIX: &str = "/org/olo/prompt/";

/// What a prompt shows, as the daemon describes it (gcr's GcrPrompt
/// properties).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Props {
    pub title: String,
    /// The question, in bold ("Authentication required").
    pub message: String,
    /// The detail ("An application wants access to the keyring “login”,
    /// but it is locked").
    pub description: String,
    /// Shown as a problem: "The unlock password was incorrect".
    pub warning: String,
    /// Choosing a new password: ask for it twice.
    pub password_new: bool,
    /// A check box's label ("Automatically unlock this keyring whenever
    /// I'm logged in"), if one is shown, and whether it's ticked.
    pub choice_label: String,
    pub choice_chosen: bool,
    pub continue_label: String,
    pub cancel_label: String,
}

impl Props {
    fn update(&mut self, changes: &HashMap<String, OwnedValue>) {
        for (k, v) in changes {
            // (gcr wraps each value in a variant of its own, v holding v:
            // peeled, or every text read as none and the prompt came up
            // blank, 2026-11-15.)
            let mut inner: &zvariant::Value<'_> = v;
            while let zvariant::Value::Value(boxed) = inner {
                inner = boxed;
            }
            let s = || inner.downcast_ref::<zvariant::Str<'_>>().ok().map(|s| s.to_string());
            let b = || inner.downcast_ref::<bool>().ok();
            match k.as_str() {
                "title" => self.title = s().unwrap_or_default(),
                "message" => self.message = s().unwrap_or_default(),
                "description" => self.description = s().unwrap_or_default(),
                "warning" => self.warning = s().unwrap_or_default(),
                "password-new" => self.password_new = b().unwrap_or(false),
                "choice-label" => self.choice_label = s().unwrap_or_default(),
                "choice-chosen" => self.choice_chosen = b().unwrap_or(false),
                "continue-label" => self.continue_label = s().unwrap_or_default(),
                "cancel-label" => self.cancel_label = s().unwrap_or_default(),
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Ask for a password.
    Password,
    /// Ask to go ahead or not.
    Confirm,
}

/// What the prompter asks of the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Show prompt `id` (again, if it's already up: a wrong password comes
    /// back with a `warning`), and wait for [`Prompter::answer`].
    Show { id: u64, kind: Kind, props: Props },
    /// Close prompt `id`: it's over, answered or not.
    Close(u64),
}

/// The user's answer to a prompt.
pub enum Answer {
    /// The password (for [`Kind::Password`]).
    Password(String),
    /// Go ahead (for [`Kind::Confirm`]).
    Continue,
    Cancel,
}

type Handler = Arc<dyn Fn(Event) + Send + Sync>;

/// One caller's prompting: the daemon's callback object.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Callback {
    sender: String,
    path: String,
}

struct Active {
    id: u64,
    callback: Callback,
    exchange: Exchange,
    props: Props,
    /// Shown and waiting for the user (else waiting for the daemon).
    asking: Option<Kind>,
    /// Dropping this ends the deadline for the caller's next request.
    waiting: Option<async_channel::Sender<()>>,
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Callback>,
    active: Option<Active>,
    next_id: u64,
}

struct Shared {
    state: Mutex<State>,
    on: Handler,
    conn: Mutex<Option<Connection>>,
    answer: std::time::Duration,
}

impl Shared {
    fn conn(&self) -> Option<Connection> {
        self.conn.lock().unwrap().clone()
    }

    /// Start the next waiting prompt, if none is active: send our half of
    /// the key exchange.
    fn next(self: &Arc<Self>) {
        let (id, sent) = {
            let mut st = self.state.lock().unwrap();
            if st.active.is_some() {
                return;
            }
            let Some(callback) = st.waiting.pop_front() else { return };
            st.next_id += 1;
            let exchange = if callback.path.starts_with(OLO_CALLBACK_PREFIX) { Exchange::new_with_pq() } else { Exchange::new() };
            let sent = exchange.begin();
            st.active = Some(Active { id: st.next_id, callback, exchange, props: Props::default(), asking: None, waiting: None });
            (st.next_id, sent)
        };
        self.ready(id, "", HashMap::new(), sent);
    }

    /// Call the daemon's `PromptReady`, off the caller's thread. If the
    /// daemon can't take it, that prompting is over.
    fn ready(self: &Arc<Self>, id: u64, reply: &'static str, props: HashMap<&'static str, zvariant::Value<'static>>, exchange: String) {
        let Some(conn) = self.conn() else { return };
        let (waiting, advanced) = async_channel::bounded::<()>(1);
        let callback = {
            let mut st = self.state.lock().unwrap();
            let Some(a) = st.active.as_mut().filter(|a| a.id == id && a.asking.is_none()) else { return };
            a.waiting = Some(waiting);
            a.callback.clone()
        };
        let me = self.clone();
        conn.executor()
            .spawn(
                async move {
                    let Ok(conn) = me.conn().ok_or(()) else { return };
                    // Acknowledging PromptReady isn't enough. The caller
                    // must ask for a prompt or release its place in line.
                    // The person answering the prompt has no deadline.
                    let ready = async {
                        conn.call_method(Some(callback.sender.as_str()), callback.path.as_str(), Some(CALLBACK), "PromptReady", &(reply, props, exchange)).await?;
                        futures_lite::future::pending::<Result<()>>().await
                    };
                    let next = async {
                        let _ = advanced.recv().await;
                        Ok(())
                    };
                    if let Err(e) = within(me.answer, futures_lite::future::or(next, ready)).await {
                        tracing::debug!("keyring prompt: the caller didn't continue: {e}");
                        me.stop(&callback, true, Some(&advanced));
                    }
                },
                "keyring-prompt-ready",
            )
            .detach();
    }

    /// End `callback`'s prompting (closing its window), telling the daemon
    /// if `done`; then the next one may start.
    fn stop(self: &Arc<Self>, callback: &Callback, done: bool, expired: Option<&async_channel::Receiver<()>>) {
        let closed = {
            let mut st = self.state.lock().unwrap();
            // The same caller and path can already be asking again.
            if expired.is_some_and(|wait| wait.is_closed()) {
                return;
            }
            let before = st.waiting.len();
            st.waiting.retain(|c| c != callback);
            match &st.active {
                Some(a) if a.callback == *callback => st.active.take().map(|a| a.id),
                _ if st.waiting.len() != before => None,
                _ => return,
            }
        };
        if let Some(id) = closed {
            (self.on)(Event::Close(id));
        }
        if done && let Some(conn) = self.conn() {
            let callback = callback.clone();
            let c = conn.clone();
            conn.executor()
                .spawn(
                    async move {
                        let _ = c.call_method(Some(callback.sender.as_str()), callback.path.as_str(), Some(CALLBACK), "PromptDone", &()).await;
                    },
                    "keyring-prompt-done",
                )
                .detach();
        }
        self.next();
    }

    /// Everything from a caller that has left the bus.
    fn vanished(self: &Arc<Self>, name: &str) {
        let gone: Vec<Callback> = {
            let st = self.state.lock().unwrap();
            st.waiting.iter().chain(st.active.as_ref().map(|a| &a.callback)).filter(|c| c.sender == name).cloned().collect()
        };
        for c in gone {
            self.stop(&c, false, None);
        }
    }
}

const FAILED: &str = "org.freedesktop.DBus.Error.Failed";
const INVALID: &str = "org.freedesktop.DBus.Error.InvalidArgs";

/// What a call leads to once its reply has gone: the daemon must have its
/// reply before it hears from us again (gcr-system-prompt.c gets confused
/// otherwise), so nothing happens from inside the call.
enum Then {
    Nothing,
    Next,
    Show(Event),
    Stop(Callback),
}

type Reply = std::result::Result<(), (&'static str, String)>;

impl Shared {
    /// One of the daemon's `org.gnome.keyring.internal.Prompter` calls.
    fn call(&self, member: &str, sender: &str, body: &zbus::message::Body) -> (Reply, Then) {
        let invalid = || (Err((INVALID, "Invalid arguments".to_string())), Then::Nothing);
        let failed = |m: &str| (Err((FAILED, m.to_string())), Then::Nothing);
        let callback = |path: &zvariant::ObjectPath<'_>| Callback { sender: sender.to_string(), path: path.to_string() };
        match member {
            "BeginPrompting" => {
                let Ok((path,)) = body.deserialize::<(zvariant::ObjectPath<'_>,)>() else { return invalid() };
                let c = callback(&path);
                let mut st = self.state.lock().unwrap();
                if st.waiting.contains(&c) || st.active.as_ref().is_some_and(|a| a.callback == c) {
                    return failed("Already begun prompting for this prompt callback");
                }
                if st.waiting.len() >= 64 {
                    return failed("Too many prompts are waiting");
                }
                st.waiting.push_back(c);
                (Ok(()), Then::Next)
            }
            "PerformPrompt" => {
                let Ok((path, kind, properties, exchange)) = body.deserialize::<(zvariant::ObjectPath<'_>, String, HashMap<String, OwnedValue>, String)>() else {
                    return invalid();
                };
                let c = callback(&path);
                let kind = match kind.as_str() {
                    "password" => Kind::Password,
                    "confirm" => Kind::Confirm,
                    _ => return (Err((INVALID, "Invalid type argument".into())), Then::Nothing),
                };
                let mut st = self.state.lock().unwrap();
                let Some(a) = st.active.as_mut().filter(|a| a.callback == c) else {
                    return failed("Not begun prompting for this prompt callback");
                };
                if a.asking.is_some() {
                    return failed("Already performing a prompt for this prompt callback");
                }
                if !a.exchange.receive(&exchange) {
                    return (Err((INVALID, "Invalid secret exchange received".into())), Then::Nothing);
                }
                a.props.update(&properties);
                a.waiting = None;
                a.asking = Some(kind);
                (Ok(()), Then::Show(Event::Show { id: a.id, kind, props: a.props.clone() }))
            }
            "StopPrompting" => {
                let Ok((path,)) = body.deserialize::<(zvariant::ObjectPath<'_>,)>() else { return invalid() };
                (Ok(()), Then::Stop(callback(&path)))
            }
            _ => (Err(("org.freedesktop.DBus.Error.UnknownMethod", format!("No method {member}"))), Then::Nothing),
        }
    }

    /// Answer the calls made to us, in order.
    async fn serve(self: Arc<Self>, conn: Connection, mut calls: zbus::MessageStream) {
        use futures_lite::StreamExt;
        while let Some(Ok(msg)) = calls.next().await {
            let header = msg.header();
            if header.message_type() == zbus::message::Type::Signal
                && header.sender().is_some_and(|s| s.as_str() == "org.freedesktop.DBus")
                && header.interface().is_some_and(|i| i.as_str() == "org.freedesktop.DBus")
                && header.member().is_some_and(|m| m.as_str() == "NameOwnerChanged")
                && let Ok((name, _, new)) = msg.body().deserialize::<(String, String, String)>()
                && new.is_empty()
                && name.starts_with(':')
            {
                self.vanished(&name);
                continue;
            }
            if header.message_type() != zbus::message::Type::MethodCall || header.path().is_none_or(|p| p.as_str() != PATH) {
                continue;
            }
            let member = header.member().map(|m| m.to_string()).unwrap_or_default();
            let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
            let (reply, then) = if header.interface().is_some_and(|i| i.as_str() == IFACE) {
                self.call(&member, &sender, &msg.body())
            } else {
                (Err(("org.freedesktop.DBus.Error.UnknownInterface", "No such interface".into())), Then::Nothing)
            };
            let sent = match reply {
                Ok(()) => conn.reply(&header, &()).await,
                Err((name, text)) => conn.reply_error(&header, name, &text).await,
            };
            if let Err(e) = sent {
                tracing::debug!("keyring prompt: couldn't reply to {member}: {e}");
            }
            match then {
                Then::Nothing => {}
                Then::Next => self.next(),
                Then::Show(e) => (self.on)(e),
                Then::Stop(c) => self.stop(&c, true, None),
            }
        }
    }
}

/// The session's keyring prompter. Dropping it gives the names up.
pub struct Prompter {
    shared: Arc<Shared>,
    conn: zbus::blocking::Connection,
}

impl Prompter {
    /// Serve the keyring's prompts on the session bus. `on` is called from
    /// zbus's thread; hand the event to the UI.
    pub fn serve(on: impl Fn(Event) + Send + Sync + 'static) -> Result<Prompter> {
        Self::on_bus(zbus::blocking::connection::Builder::session()?.method_timeout(crate::bus::ANSWER).build()?, Arc::new(on), crate::bus::ANSWER)
    }

    fn on_bus(conn: zbus::blocking::Connection, on: Handler, answer: std::time::Duration) -> Result<Prompter> {
        let shared = Arc::new(Shared { state: Mutex::new(State::default()), on, conn: Mutex::new(None), answer });
        let inner = conn.inner().clone();
        *shared.conn.lock().unwrap() = Some(inner.clone());
        // Listening before the names are ours, so no call is missed.
        let calls = zbus::MessageStream::from(&inner);
        // Subscribe before either name is public. Read departures on the
        // same stream as requests so Close can never overtake Show.
        let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
        dbus.add_match_rule(
            zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender("org.freedesktop.DBus")?.interface("org.freedesktop.DBus")?.member("NameOwnerChanged")?.arg(2, "")?.build(),
        )?;
        // (gcr-prompter gives a name to nobody: where it was started
        // before the session named Olo's for these, they are ours once it
        // ends, 10 s after its last prompt.)
        // (Through the bus directly: zbus's own request_name expects an
        // object server, which this doesn't use, so that calls are answered
        // before anything follows from them.)
        for name in [SYSTEM_NAME, PRIVATE_NAME] {
            let name = zbus::names::WellKnownName::try_from(name)?;
            let reply = dbus.request_name(name.clone(), zbus::fdo::RequestNameFlags::ReplaceExisting.into())?;
            if reply == zbus::fdo::RequestNameReply::InQueue {
                tracing::warn!("keyring prompt: another program has {name}: Olo's prompts wait until it ends");
            }
        }
        inner.executor().spawn(shared.clone().serve(inner.clone(), calls), "keyring-prompt-calls").detach();
        Ok(Prompter { shared, conn })
    }

    /// Returns when the bus has gone, and the names and prompts with it.
    /// (Asleep until then.)
    pub fn wait_until_closed(&self) {
        zbus::block_on(self.conn.inner().closed());
    }

    /// Answer prompt `id` (`choice` is the check box, if one was shown).
    pub fn answer(&self, id: u64, answer: Answer, choice: bool) {
        let sent = {
            let mut st = self.shared.state.lock().unwrap();
            let Some(a) = st.active.as_mut().filter(|a| a.id == id && a.asking.is_some()) else { return };
            a.asking = None;
            a.props.choice_chosen = choice;
            let mut props: HashMap<&'static str, zvariant::Value<'static>> = HashMap::new();
            // gcr wraps each value in a variant of its own (v holding v).
            let wrap = |v: zvariant::Value<'static>| zvariant::Value::Value(Box::new(v));
            if !a.props.choice_label.is_empty() {
                props.insert("choice-chosen", wrap(choice.into()));
            }
            let (reply, exchange) = match answer {
                Answer::Password(mut p) => {
                    if a.props.password_new {
                        props.insert("password-strength", wrap(strength(&p).into()));
                    }
                    let sent = a.exchange.send(Some(p.as_bytes()));
                    // SAFETY: zero bytes keep the string valid UTF-8.
                    unsafe { p.as_bytes_mut().fill(0) };
                    ("yes", sent)
                }
                Answer::Continue => ("yes", a.exchange.send(None)),
                Answer::Cancel => ("no", a.exchange.send(None)),
            };
            (reply, props, exchange)
        };
        let (reply, props, exchange) = sent;
        self.shared.ready(id, reply, props, exchange);
    }
}

/// Wait for the session's agent to take `name`, one of the prompter's:
/// true once it has it, so the bus gives it what was asked meanwhile.
/// False if it isn't coming, so the bus says so to whoever asked: it was
/// stopped, it ended too often, or the session is over.
pub fn wait_for_agent(name: &str) -> bool {
    // (Without one limit for it all: a first login takes what it takes.)
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = (|| -> Result<bool> {
        let conn = zbus::blocking::connection::Builder::session()?.build()?;
        let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
        // (Listened for before looking, so the moment it's taken isn't missed.)
        let changes = dbus.receive_name_owner_changed_with_args(&[(0, name)])?;
        let taken = tx.clone();
        std::thread::spawn(move || {
            let mut owners = changes.into_iter().filter_map(|c| Some(c.args().ok()?.new_owner().is_some()));
            let _ = taken.send(owners.any(|owned| owned));
        });
        Ok(dbus.name_has_owner(BusName::try_from(name)?)?)
    })();
    match owned {
        Ok(true) => return true,
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("keyring prompt: couldn't wait for {name}: {e}");
            return false;
        }
    }
    std::thread::spawn(move || {
        while_the_agent_runs();
        let _ = tx.send(false);
    });
    rx.recv().unwrap_or(false)
}

/// Returns once the session doesn't run its agent, and won't again by
/// itself. (Asleep until its services change.)
fn while_the_agent_runs() {
    use olo_protocol::services::{Ask, Said, State, socket_path};
    use std::io::{BufRead as _, Write as _};
    // (Asked again where the connection ended and the session didn't: an
    // upgrade that couldn't keep it. A session that keeps ending it without
    // a word isn't answering.)
    let mut unanswered = 0;
    while unanswered < 3
        && let Some(display) = olo_xdg::session::real_display()
    {
        unanswered += 1;
        let Ok(mut session) = std::os::unix::net::UnixStream::connect(socket_path(&olo_xdg::runtime_dir(), &display)) else { return };
        let Ok(mut ask) = serde_json::to_vec(&Ask::Watch) else { return };
        ask.push(b'\n');
        if session.write_all(&ask).is_err() {
            continue;
        }
        for line in std::io::BufReader::new(session).lines().map_while(std::io::Result::ok) {
            let Ok(Said::Services { services }) = serde_json::from_str(&line) else { return };
            if !services.iter().any(|s| s.program == "olo-polkit-agent" && s.state == State::Running) {
                return;
            }
            unanswered = 0;
        }
    }
}

/// What the prompter calls back on ([`ask_password`]'s side).
struct Asking {
    tx: async_channel::Sender<Told>,
}

/// What an asker is told while it waits.
enum Told {
    /// The prompter's reply, and its half of the exchange.
    Ready(String, String, String),
    Done(String),
}

#[zbus::interface(name = "org.gnome.keyring.internal.Prompter.Callback")]
impl Asking {
    fn prompt_ready(&self, reply: String, _properties: HashMap<String, OwnedValue>, exchange: String, #[zbus(header)] header: zbus::message::Header<'_>) {
        if let Some(sender) = header.sender()
            && self.tx.try_send(Told::Ready(sender.to_string(), reply, exchange)).is_err()
        {
            self.tx.close();
        }
    }

    fn prompt_done(&self, #[zbus(header)] header: zbus::message::Header<'_>) {
        if let Some(sender) = header.sender()
            && self.tx.try_send(Told::Done(sender.to_string())).is_err()
        {
            self.tx.close();
        }
    }
}

/// Say on `tx` when the connection `prompter` leaves the bus, or has by now.
async fn say_when_gone(conn: &Connection, prompter: &zbus::names::UniqueName<'_>, tx: async_channel::Sender<Told>) -> Result<()> {
    use futures_lite::StreamExt;
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let mut changes = dbus.receive_name_owner_changed_with_args(&[(0, prompter.as_str())]).await?;
    let gone = tx.clone();
    // (A connection's own name changes once, as it goes. The changes also
    // end with this asker's own connection, and nothing comes after that.)
    conn.executor()
        .spawn(
            async move {
                changes.next().await;
                gone.close();
            },
            "keyring-prompt-gone",
        )
        .detach();
    if !dbus.name_has_owner(prompter.clone().into()).await? {
        tx.close();
    }
    Ok(())
}

/// `call`'s answer, or an error if it takes too long: for what a running
/// prompter or the bus answers by itself.
async fn soon<T>(call: impl Future<Output = Result<T>>) -> Result<T> {
    within(crate::bus::ANSWER, call).await
}

async fn within<T>(limit: std::time::Duration, call: impl Future<Output = Result<T>>) -> Result<T> {
    let late = async {
        async_io::Timer::after(limit).await;
        Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
    };
    futures_lite::future::or(call, late).await
}

/// `BeginPrompting` for `callback`: the connection that took it. The bus
/// holds the call until the session's agent is there, however long that is.
/// Once there is a prompter it answers [`soon`], or not at all: one that
/// drops the name has the call all the same.
async fn begin(conn: &Connection, callback: &zvariant::ObjectPath<'_>) -> std::result::Result<zbus::names::OwnedUniqueName, NoAnswer> {
    use futures_lite::{StreamExt, future};
    // (On this connection and before the call: the bus says who took the
    // name before it says what became of the call.)
    let (mut owners, mut had_one) = soon(async {
        let dbus = zbus::fdo::DBusProxy::new(conn).await?;
        let owners = dbus.receive_name_owner_changed_with_args(&[(0, SYSTEM_NAME)]).await?;
        Ok((owners, dbus.name_has_owner(BusName::try_from(SYSTEM_NAME)?).await?))
    })
    .await?;
    let late = async {
        if !had_one {
            owners.next().await.ok_or_else(|| zbus::Error::Failure("the bus went away".into()))?;
            had_one = true;
        }
        soon(future::pending()).await
    };
    match future::or(conn.call_method(Some(SYSTEM_NAME), PATH, Some(IFACE), "BeginPrompting", &(callback,)), late).await {
        Ok(begun) => Ok(begun.header().sender().ok_or(zbus::Error::MissingField)?.to_owned().into()),
        // The bus says no, and no prompter was there to take it.
        Err(e @ zbus::Error::MethodError(..)) if !had_one && future::poll_once(owners.next()).await.is_none() => Err(NoAnswer::NotAsked(e)),
        Err(e) => Err(NoAnswer::Lost(e)),
    }
}

/// Why [`ask_password`] has no answer.
#[derive(Debug)]
pub enum NoAnswer {
    /// Nobody took the question: the session doesn't run its agent, and
    /// won't start it by itself.
    NotAsked(zbus::Error),
    /// There was a prompter, but it went away or didn't answer, or its reply
    /// was an error or made no sense. Or the bus itself went away.
    Lost(zbus::Error),
}

impl From<zbus::Error> for NoAnswer {
    fn from(e: zbus::Error) -> NoAnswer {
        NoAnswer::Lost(e)
    }
}

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoAnswer::NotAsked(e) => write!(f, "no prompter took the question: {e}"),
            NoAnswer::Lost(e) => write!(f, "{e}"),
        }
    }
}

/// Ask the person for a password through the session's prompter (Olo's
/// window, the one gnome-keyring asks through), as gnome-keyring does:
/// the client side of the protocol above, for a program keeping secrets
/// of its own (olo-secrets). `check` says whether an answer is right, or
/// gives the warning to ask again with. The password, or None if the person
/// cancelled. Blocks until answered: call it from a worker thread.
pub fn ask_password(props: &Props, check: impl FnMut(&str) -> std::result::Result<(), String>) -> std::result::Result<Option<zeroize::Zeroizing<String>>, NoAnswer> {
    ask_password_until(props, &PromptEnd::default(), check)
}

/// One password question. Dismiss, disconnect and a reply compete to
/// end it. Closing the channel also wakes a worker waiting for the agent.
pub struct PromptEnd(async_channel::Sender<()>, async_channel::Receiver<()>);

impl Default for PromptEnd {
    fn default() -> Self {
        let (tx, rx) = async_channel::bounded(1);
        Self(tx, rx)
    }
}

impl PromptEnd {
    /// True only for the first caller to end this question.
    pub fn end(&self) -> bool {
        self.0.close()
    }

    pub fn ended(&self) -> bool {
        self.0.is_closed()
    }
}

/// Like [`ask_password`], but the requester may dismiss its window.
pub fn ask_password_until(props: &Props, end: &PromptEnd, mut check: impl FnMut(&str) -> std::result::Result<(), String>) -> std::result::Result<Option<zeroize::Zeroizing<String>>, NoAnswer> {
    use zbus::proxy::MethodFlags;
    if end.ended() {
        return Ok(None);
    }
    let path = format!("{OLO_CALLBACK_PREFIX}p{}", std::process::id());
    let callback = zvariant::ObjectPath::try_from(path.as_str()).map_err(zbus::Error::from)?;
    let (tx, rx) = async_channel::bounded(2);
    // A connection for this prompt alone. The bus holds `BeginPrompting`
    // until the session's agent is there, which at a login can take longer
    // than the 10 s that `bus::session` gives an answer. ([`wait_for_agent`]
    // ends it where the agent isn't coming.) What the prompter calls back is
    // served from the start: zbus doesn't say when an object added later
    // hears its calls, and a `PromptReady` it missed was waited for forever.
    let conn = zbus::blocking::connection::Builder::session()?.serve_at(path.as_str(), Asking { tx: tx.clone() })?.build()?;
    let mut owner = None;
    let ask = async {
        let taker = &*owner.insert(begin(conn.inner(), &callback).await?);
        soon(say_when_gone(conn.inner(), taker, tx)).await?;
        // Only the connection that took BeginPrompting can answer.
        let told = || async {
            loop {
                match rx.recv().await {
                    Ok(Told::Ready(from, reply, exchange)) if from == taker.as_str() => return Ok(Some((reply, exchange))),
                    Ok(Told::Done(from)) if from == taker.as_str() => return Ok(None),
                    Ok(_) => continue,
                    Err(_) => return Err(zbus::Error::Failure("the prompter went away".into())),
                }
            }
        };
        // Its half of the exchange first.
        let Some((_, theirs)) = told().await? else { return Ok(None) };
        let mut exchange = Exchange::new();
        if !exchange.receive(&theirs) {
            return Err(zbus::Error::Failure("the prompter's key exchange made no sense".into()).into());
        }
        let mut props = props.clone();
        loop {
            let wrap = |v: zvariant::Value<'static>| zvariant::Value::Value(Box::new(v));
            let mut dict: HashMap<&str, zvariant::Value<'static>> = HashMap::new();
            for (k, v) in [
                ("title", &props.title),
                ("message", &props.message),
                ("description", &props.description),
                ("warning", &props.warning),
                ("continue-label", &props.continue_label),
                ("cancel-label", &props.cancel_label),
            ] {
                dict.insert(k, wrap(v.clone().into()));
            }
            dict.insert("password-new", wrap(props.password_new.into()));
            // (Only `BeginPrompting` may have a prompter started: another
            // one doesn't know this prompt.)
            if end.ended() {
                return Ok(None);
            }
            soon(conn.inner().call_method(Some(taker.as_str()), PATH, Some(IFACE), "PerformPrompt", &(&callback, "password", dict, exchange.begin()))).await?;
            let Some((reply, answer)) = told().await? else { return Ok(None) };
            if end.ended() || reply != "yes" {
                return Ok(None);
            }
            let Some(bytes) = exchange.open(&answer) else { return Err(zbus::Error::Failure("the prompter's answer couldn't be read".into()).into()) };
            let password = zeroize::Zeroizing::new(String::from_utf8_lossy(&bytes).into_owned());
            match check(&password) {
                Ok(()) => return Ok(Some(password)),
                Err(why) => props.warning = why,
            }
        }
    };
    let cancelled = async {
        let _ = end.1.recv().await;
        Ok(None)
    };
    let asked = zbus::block_on(futures_lite::future::or(cancelled, ask));
    if let Some(owner) = owner
        && let Ok(prompter) = zbus::blocking::Proxy::new(&conn, owner.as_str(), PATH, IFACE)
    {
        let _ = prompter.call_with_flags::<_, _, ()>("StopPrompting", MethodFlags::NoAutoStart | MethodFlags::NoReplyExpected, &(&callback,));
    }
    let _ = conn.close();
    asked
}

/// gcr's password strength (gcr-prompt-dialog.c): 0 empty, else 1 plus
/// one for each kind of character beyond the first (up to 4) once it's
/// eight or more long.
fn strength(p: &str) -> i32 {
    if p.is_empty() {
        return 0;
    }
    let kinds = [p.chars().any(|c| c.is_lowercase()), p.chars().any(|c| c.is_uppercase()), p.chars().any(|c| c.is_ascii_digit()), p.chars().any(|c| !c.is_alphanumeric())];
    let n = kinds.iter().filter(|k| **k).count() as i32;
    if p.chars().count() >= 8 { n.max(1) } else { 1 }
}

/// RFC 3526's 1536-bit MODP group (generator 2), egg-dh.c's
/// "ietf-ike-grp-modp-1536".
const PRIME_1536: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA237327FFFFFFFFFFFFFFFF";

fn prime() -> BigUint {
    BigUint::parse_bytes(PRIME_1536.as_bytes(), 16).expect("prime")
}

/// One side of the keyring prompt secret exchange: negotiates post-quantum
/// `"sx-mlkem1024-1"` (FIPS 203 ML-KEM-1024 + HKDF-SHA-384 + 256-bit
/// XChaCha20-Poly1305) when both peers are Olo, seamlessly falling back to
/// gcr's `"sx-aes-1"` (1536-bit DH + AES-128-CBC) for external
/// `gnome-keyring-daemon` or pre-upgrade peers.
struct Exchange {
    private: BigUint,
    public: Vec<u8>,
    key: Option<[u8; 16]>,
    /// Prompter-side ML-KEM-1024 initiator (offered alongside `sx-aes-1` to
    /// Olo callers so pre-upgrade callers fall back seamlessly).
    pq_init: Option<olo_pqc::kem::Initiator>,
    /// Asker-side ML-KEM-1024 ciphertext to return in `PerformPrompt`.
    pq_ct: Option<Vec<u8>>,
    /// Established 256-bit ML-KEM-1024 session key once negotiated.
    pq_key: Option<olo_pqc::kem::SessionKey>,
}

impl Exchange {
    fn new() -> Exchange {
        let p = prime();
        let bits = p.bits();
        // A random exponent below 2^(bits - 1), not zero (egg_dh_gen_pair).
        let mut private = BigUint::ZERO;
        while private == BigUint::ZERO {
            let mut bytes = vec![0u8; bits.div_ceil(8) as usize];
            getrandom::fill(&mut bytes).expect("random");
            private = BigUint::from_bytes_be(&bytes);
            for b in (bits - 1)..(bytes.len() as u64 * 8) {
                private.set_bit(b, false);
            }
        }
        let public = BigUint::from(2u32).modpow(&private, &p).to_bytes_be();
        Exchange { private, public, key: None, pq_init: None, pq_ct: None, pq_key: None }
    }

    fn new_with_pq() -> Exchange {
        let mut ex = Exchange::new();
        ex.pq_init = olo_pqc::kem::Initiator::generate().ok();
        ex
    }

    /// Whether this exchange negotiated post-quantum ML-KEM-1024.
    #[cfg(test)]
    fn is_pq(&self) -> bool {
        self.pq_key.is_some()
    }

    /// The first message: our public key(s), or our encapsulated ML-KEM-1024
    /// ciphertext if we already responded to the prompter's `sx-mlkem1024-1` offer.
    fn begin(&self) -> String {
        if let Some(ct) = &self.pq_ct {
            return format_section(PQ_PROTOCOL, &[("ct", ct)]);
        }
        if let Some(init) = &self.pq_init {
            let mut out = format_section(PQ_PROTOCOL, &[("ek", init.encapsulation_key())]);
            out.push('\n');
            out.push_str(&format_section(PROTOCOL, &[("public", &self.public)]));
            return out;
        }
        format_section(PROTOCOL, &[("public", &self.public)])
    }

    /// Take the other side's message: derive the shared key (once). Prefers
    /// `[sx-mlkem1024-1]` when present, seamlessly falling back to `[sx-aes-1]`.
    fn receive(&mut self, text: &str) -> bool {
        if self.pq_key.is_some() || self.key.is_some() {
            return true;
        }
        let pq_fields = parse_section(text, PQ_PROTOCOL);
        if let (Some(init), Some(ct)) = (&self.pq_init, pq_fields.get("ct")) {
            if let Ok(key) = init.finish(ct, PQ_DOMAIN) {
                self.pq_key = Some(key);
                return true;
            }
            return false;
        }
        if let Some(ek) = pq_fields.get("ek") {
            if let Ok((ct, key)) = olo_pqc::kem::respond(ek, PQ_DOMAIN) {
                self.pq_ct = Some(ct);
                self.pq_key = Some(key);
                return true;
            }
            return false;
        }
        let fields = parse_section(text, PROTOCOL);
        let Some(peer) = fields.get("public") else { return false };
        let p = prime();
        let peer = BigUint::from_bytes_be(peer);
        if peer <= BigUint::from(1u32) || peer >= p {
            return false;
        }
        let shared = padded(&peer.modpow(&self.private, &p), &p);
        let mut key = [0u8; 16];
        if hkdf::Hkdf::<sha2::Sha256>::new(None, &shared).expand(&[], &mut key).is_err() {
            return false;
        }
        self.key = Some(key);
        true
    }

    /// The secret in the other side's message, decrypted.
    fn open(&self, text: &str) -> Option<zeroize::Zeroizing<Vec<u8>>> {
        if let Some(pq_key) = &self.pq_key {
            let fields = parse_section(text, PQ_PROTOCOL);
            return pq_key.open(fields.get("nonce")?, fields.get("secret")?);
        }
        let fields = parse_section(text, PROTOCOL);
        decrypt(self.key.as_ref()?, fields.get("iv")?, fields.get("secret")?).map(zeroize::Zeroizing::new)
    }

    /// Our reply, with `secret` encrypted under the shared key.
    fn send(&self, secret: Option<&[u8]>) -> String {
        if let Some(pq_key) = &self.pq_key {
            let Some(secret) = secret else { return format_section(PQ_PROTOCOL, &[]) };
            let (nonce, sealed) = pq_key.seal(secret).expect("ML-KEM-1024 prompt seal");
            return format_section(PQ_PROTOCOL, &[("nonce", &nonce), ("secret", &sealed)]);
        }
        let (Some(secret), Some(key)) = (secret, self.key) else { return format_section(PROTOCOL, &[("public", &self.public)]) };
        let mut iv = [0u8; 16];
        getrandom::fill(&mut iv).expect("random");
        let sealed = encrypt(&key, &iv, secret);
        format_section(PROTOCOL, &[("public", &self.public), ("secret", &sealed), ("iv", &iv)])
    }
}

/// `n`'s bytes, big-endian, as long as the prime's: the shared secret as
/// egg_dh_gen_secret writes it (zeros first), so HKDF sees the same bytes
/// the other side does (unpadded, one exchange in 256 got another key).
pub fn padded(n: &BigUint, prime: &BigUint) -> Vec<u8> {
    let bytes = n.to_bytes_be();
    let len = prime.bits().div_ceil(8) as usize;
    let mut out = vec![0u8; len.saturating_sub(bytes.len())];
    out.extend_from_slice(&bytes);
    out
}

fn encrypt(key: &[u8; 16], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
    let mut buf = vec![0u8; (plain.len() / 16 + 1) * 16];
    buf[..plain.len()].copy_from_slice(plain);
    let n = cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into()).encrypt_padded::<Pkcs7>(&mut buf, plain.len()).expect("room for the padding").len();
    buf.truncate(n);
    buf
}

fn decrypt(key: &[u8; 16], iv: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
    let mut buf = sealed.to_vec();
    let iv: &[u8; 16] = iv.try_into().ok()?;
    let n = cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into()).decrypt_padded::<Pkcs7>(&mut buf).ok()?.len();
    buf.truncate(n);
    Some(buf)
}

/// GKeyFile text: `[section]` then `name=base64` lines.
fn format_section(section: &str, fields: &[(&str, &[u8])]) -> String {
    use base64::Engine as _;
    let mut out = format!("[{section}]\n");
    for (k, v) in fields {
        out.push_str(&format!("{k}={}\n", base64::engine::general_purpose::STANDARD.encode(v)));
    }
    out
}

fn parse_section(text: &str, section: &str) -> HashMap<String, Vec<u8>> {
    use base64::Engine as _;
    let mut out = HashMap::new();
    let mut ours = false;
    for line in text.lines().map(str::trim) {
        if let Some(group) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            ours = group == section;
        } else if ours
            && let Some((k, v)) = line.split_once('=')
            && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(v.trim())
        {
            out.insert(k.trim().to_string(), bytes);
        }
    }
    out
}

#[cfg(test)]
fn parse_exchange(text: &str) -> HashMap<String, Vec<u8>> {
    parse_section(text, PROTOCOL)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Idle {
        name: &'static str,
        notices: std::sync::mpsc::Sender<&'static str>,
    }

    #[zbus::interface(name = "org.gnome.keyring.internal.Prompter.Callback")]
    impl Idle {
        fn prompt_ready(&self, _reply: String, _properties: HashMap<String, OwnedValue>, _exchange: String) {
            let _ = self.notices.send(self.name);
        }

        fn prompt_done(&self) {}
    }

    #[test]
    fn a_caller_that_accepts_ready_but_never_prompts_cannot_block_the_next_caller() {
        use std::time::Duration;
        let dir = crate::test_dir::create(std::path::Path::new("/var/tmp"), "olo-prompter-", 8);
        let address = format!("unix:path={}", dir.path().join("bus").display());
        let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
        std::thread::scope(|scope| {
            let (stop, stopped) = async_channel::bounded::<()>(1);
            scope.spawn(move || {
                zbus::block_on(async {
                    futures_lite::future::or(bus.run(), async {
                        let _ = stopped.recv().await;
                        Ok(())
                    })
                    .await
                    .unwrap();
                    bus.cleanup().await.unwrap();
                })
            });
            let limit = Duration::from_secs(5);
            let connect = || zbus::blocking::connection::Builder::address(address.as_str()).unwrap().method_timeout(limit);
            let (windows, events) = std::sync::mpsc::channel();
            let _prompter = Prompter::on_bus(
                connect().build().unwrap(),
                Arc::new(move |event| {
                    let _ = windows.send(event);
                }),
                Duration::from_secs(1),
            )
            .unwrap();
            let (notices, ready) = std::sync::mpsc::channel();
            let callback = zvariant::ObjectPath::try_from("/test").unwrap();
            let exchange = Exchange::new().begin();
            let begin = |name| {
                let conn = connect().serve_at("/test", Idle { name, notices: notices.clone() }).unwrap().build().unwrap();
                conn.call_method(Some(SYSTEM_NAME), PATH, Some(IFACE), "BeginPrompting", &(&callback,)).unwrap();
                conn
            };
            let _stalled = begin("first");
            assert_eq!(ready.recv_timeout(limit), Ok("first"));
            let next = begin("second");
            assert_eq!(ready.recv_timeout(limit), Ok("second"), "the stalled caller kept the prompter");
            // The next caller disconnects as soon as PerformPrompt returns.
            // Its window must close after Show, even if the looper has yet
            // to read either event. All callers use the same callback path.
            events.try_iter().for_each(drop);
            let properties = HashMap::<&str, zvariant::Value<'_>>::new();
            next.call_method(Some(SYSTEM_NAME), PATH, Some(IFACE), "PerformPrompt", &(&callback, "password", properties, exchange)).unwrap();
            next.close().unwrap();
            let Event::Show { id, .. } = events.recv_timeout(limit).unwrap() else { panic!("the window closed before Show") };
            assert_eq!(events.recv_timeout(limit), Ok(Event::Close(id)));
            let _last = begin("third");
            assert_eq!(ready.recv_timeout(limit), Ok("third"), "the disconnected caller kept the prompter");
            drop(stop);
        });
    }

    #[test]
    fn pq_mlkem1024_prompt_exchange_and_seamless_fallback() {
        // 1. Both Olo upgraded: negotiates sx-mlkem1024-1 (ML-KEM-1024 + XChaCha20-Poly1305).
        let mut prompter = Exchange::new_with_pq();
        let mut asker = Exchange::new();
        assert!(asker.receive(&prompter.begin()));
        assert!(prompter.receive(&asker.begin()));
        assert!(prompter.is_pq() && asker.is_pq(), "upgraded Olo peers must negotiate ML-KEM-1024");
        let reply = prompter.send(Some(b"hunter2-pqc"));
        assert!(reply.starts_with("[sx-mlkem1024-1]\n"));
        assert_eq!(asker.open(&reply).unwrap().as_slice(), b"hunter2-pqc");

        // 2. Upgraded prompter + legacy asker (ignores sx-mlkem1024-1, answers with sx-aes-1):
        // falls back seamlessly to sx-aes-1.
        let mut prompter = Exchange::new_with_pq();
        let mut legacy = Exchange::new();
        let legacy_offer = format_section(PROTOCOL, &[("public", &legacy.public)]);
        let prompter_offer = prompter.begin();
        assert!(prompter_offer.contains("[sx-mlkem1024-1]") && prompter_offer.contains("[sx-aes-1]"));
        // Simulate old asker reading only [sx-aes-1] from prompter_offer:
        let aes_only = parse_section(&prompter_offer, PROTOCOL);
        assert!(legacy.receive(&format_section(PROTOCOL, &[("public", &aes_only["public"])])));
        assert!(prompter.receive(&legacy_offer));
        assert!(!prompter.is_pq() && !legacy.is_pq());
        let reply = prompter.send(Some(b"legacy-compat"));
        assert_eq!(legacy.open(&reply).unwrap().as_slice(), b"legacy-compat");
    }

    /// Both ends of the exchange, as the daemon and we would run it.
    #[test]
    fn exchanges_a_secret() {
        let mut ours = Exchange::new();
        let mut theirs = Exchange::new();
        assert!(theirs.receive(&ours.begin()));
        assert!(ours.receive(&theirs.begin()));
        assert_eq!(ours.key, theirs.key);
        let sent = parse_exchange(&ours.send(Some("hunter2 ünïcode".as_bytes())));
        assert_eq!(sent["public"], ours.public);
        let back = decrypt(&theirs.key.unwrap(), &sent["iv"], &sent["secret"]).unwrap();
        assert_eq!(back, "hunter2 ünïcode".as_bytes());
        // Block-sized secrets get a whole block of padding.
        let sent = parse_exchange(&ours.send(Some(&[7u8; 16])));
        assert_eq!(sent["secret"].len(), 32);
        assert!(!parse_exchange(&ours.send(None)).contains_key("secret"));
        // Nonsense keys are refused.
        let mut fresh = Exchange::new();
        assert!(!fresh.receive("[sx-aes-1]\npublic=AQ==\n"));
        assert!(!fresh.receive("[other]\npublic=AAAA\n"));
    }

    /// With gcr itself: GCR_PEER is gcr's `begin()`; prints our reply
    /// carrying "olo-secret" for gcr to read back.
    #[test]
    #[ignore]
    fn with_gcr() {
        let mut ours = Exchange::new();
        assert!(ours.receive(&std::env::var("GCR_PEER").unwrap().replace("\\n", "\n")));
        println!("REPLY:{}", ours.send(Some(b"olo-secret")).replace('\n', "\\n"));
    }

    /// A shared secret with zeros at its front keeps them, as gcr's does.
    #[test]
    fn shared_secrets_are_the_primes_length() {
        let p = prime();
        assert_eq!(padded(&BigUint::from(0x1234u32), &p).len(), 192);
        assert_eq!(&padded(&BigUint::from(0x1234u32), &p)[190..], &[0x12, 0x34]);
        let big = &p - BigUint::from(1u32);
        assert_eq!(padded(&big, &p), big.to_bytes_be());
    }

    /// HKDF with no salt and no info (egg_hkdf_perform), against RFC 5869's
    /// test case 3.
    #[test]
    fn hkdf_matches_rfc_5869() {
        let ikm = [0x0bu8; 22];
        let mut okm = [0u8; 42];
        hkdf::Hkdf::<sha2::Sha256>::new(None, &ikm).expand(&[], &mut okm).unwrap();
        let hex: String = okm.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8");
    }

    /// Against a real gnome-keyring-daemon on a private bus (never the
    /// session's): `KEYRING_TEST_BUS=unix:path=… cargo test -p
    /// olo-system real_daemon -- --ignored --nocapture`. Makes a
    /// keyring (a new password), locks it, unlocks it with a wrong then the
    /// right password, and cancels an unlock.
    #[test]
    #[ignore]
    fn real_daemon() {
        use std::{sync::mpsc, time::Duration};
        use zvariant::{OwnedObjectPath, Value};
        const HANG_GUARD: Duration = Duration::from_secs(75);
        enum Notice {
            Window(Event),
            Completed(bool, OwnedValue),
        }
        let bus = std::env::var("KEYRING_TEST_BUS").expect("KEYRING_TEST_BUS");
        // SAFETY: set before any thread reads it.
        unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus) };
        let (tx, rx) = mpsc::channel();
        let windows = tx.clone();
        let prompter = Prompter::serve(move |e| windows.send(Notice::Window(e)).unwrap()).unwrap();
        let conn = zbus::blocking::Connection::session().unwrap();
        const SS: &str = "org.freedesktop.secrets";
        fn call<B: serde::Serialize + zvariant::DynamicType>(conn: &zbus::blocking::Connection, method: &str, body: &B) -> zbus::Message {
            conn.call_method(Some("org.freedesktop.secrets"), "/org/freedesktop/secrets", Some("org.freedesktop.Secret.Service"), method, body).unwrap()
        }
        // Run a prompt, answering each Show from `answers`; (dismissed, shows seen).
        let run = |prompt: OwnedObjectPath, answers: &mut Vec<Answer>| -> (bool, Vec<Props>, OwnedValue) {
            let proxy = zbus::blocking::Proxy::new(&conn, SS, prompt.as_str(), "org.freedesktop.Secret.Prompt").unwrap();
            let mut done = proxy.receive_signal("Completed").unwrap();
            proxy.call_method("Prompt", &("",)).unwrap();
            let mut seen = Vec::new();
            let finished = tx.clone();
            std::thread::spawn(move || {
                let m = done.next().unwrap();
                let (dismissed, result): (bool, OwnedValue) = m.body().deserialize().unwrap();
                finished.send(Notice::Completed(dismissed, result)).unwrap();
            });
            // Completed and Close come on different connections and can
            // arrive in either order. A retry shows the same window again.
            let mut open = std::collections::HashSet::new();
            let mut completed = None;
            loop {
                if open.is_empty() && let Some((d, result)) = completed {
                    return (d, seen, result);
                }
                match rx.recv_timeout(HANG_GUARD).expect("waiting for the keyring to finish and close its prompts") {
                    Notice::Window(Event::Show { id, kind, props }) => {
                        open.insert(id);
                        println!("{kind:?}: {props:?}");
                        let answer = match kind {
                            Kind::Confirm => Answer::Continue,
                            Kind::Password => {
                                seen.push(props);
                                answers.remove(0)
                            }
                        };
                        prompter.answer(id, answer, false);
                    }
                    Notice::Window(Event::Close(id)) => assert!(open.remove(&id), "closed an unknown prompt {id}"),
                    Notice::Completed(d, result) => completed = Some((d, result)),
                }
            }
        };
        let label: HashMap<&str, Value> = [("org.freedesktop.Secret.Collection.Label", Value::from("Olo test"))].into_iter().collect();
        let (collection, prompt): (OwnedObjectPath, OwnedObjectPath) = call(&conn, "CreateCollection", &(label, "")).body().deserialize().unwrap();
        let collection = if prompt.as_str() != "/" {
            let (dismissed, seen, result) = run(prompt, &mut vec![Answer::Password("olo-test-pass".into())]);
            assert!(!dismissed);
            assert!(seen[0].password_new, "{seen:?}");
            println!("new keyring: {:?}", seen[0]);
            // The new collection's path is the prompt's result.
            OwnedObjectPath::try_from(result).expect("the new keyring")
        } else {
            collection
        };
        let locked = || -> bool {
            let v: OwnedValue = conn
                .call_method(Some(SS), collection.as_str(), Some("org.freedesktop.DBus.Properties"), "Get", &("org.freedesktop.Secret.Collection", "Locked"))
                .unwrap()
                .body()
                .deserialize()
                .unwrap();
            bool::try_from(v).unwrap()
        };
        assert!(!locked());
        let _: (Vec<OwnedObjectPath>, OwnedObjectPath) = call(&conn, "Lock", &(vec![collection.clone()],)).body().deserialize().unwrap();
        assert!(locked());
        let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = call(&conn, "Unlock", &(vec![collection.clone()],)).body().deserialize().unwrap();
        let (dismissed, seen, _) = run(prompt, &mut vec![Answer::Password("wrong".into()), Answer::Password("olo-test-pass".into())]);
        println!("unlock: {seen:#?}");
        assert!(!dismissed);
        assert_eq!(seen.len(), 2);
        assert!(seen[0].warning.is_empty() && !seen[1].warning.is_empty(), "{seen:?}");
        assert!(!locked());
        let _: (Vec<OwnedObjectPath>, OwnedObjectPath) = call(&conn, "Lock", &(vec![collection.clone()],)).body().deserialize().unwrap();
        let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = call(&conn, "Unlock", &(vec![collection.clone()],)).body().deserialize().unwrap();
        let (dismissed, _, _) = run(prompt, &mut vec![Answer::Cancel]);
        assert!(dismissed);
        assert!(locked());
        // Gone again: another test on this private keyring (olo-secrets'
        // takeover unlocks every keyring, its prompter knowing only the
        // login one's password) would be asked for this one forever.
        let col = zbus::blocking::Proxy::new(&conn, SS, collection.as_str(), "org.freedesktop.Secret.Collection").unwrap();
        let prompt: OwnedObjectPath = col.call("Delete", &()).unwrap();
        if prompt.as_str() != "/" {
            run(prompt, &mut Vec::new());
        }
        let left: Vec<OwnedObjectPath> = zbus::blocking::Proxy::new(&conn, SS, "/org/freedesktop/secrets", "org.freedesktop.Secret.Service").unwrap().get_property("Collections").unwrap();
        assert!(!left.contains(&collection), "deleted: {left:?}");
    }

    #[test]
    fn reads_properties() {
        let mut p = Props::default();
        let mut m = HashMap::new();
        m.insert("message".to_string(), OwnedValue::try_from(zvariant::Value::from("Unlock")).unwrap());
        m.insert("password-new".to_string(), OwnedValue::from(true));
        m.insert("choice-label".to_string(), OwnedValue::try_from(zvariant::Value::from("Auto")).unwrap());
        p.update(&m);
        assert_eq!((p.message.as_str(), p.password_new, p.choice_label.as_str()), ("Unlock", true, "Auto"));
        assert_eq!(strength(""), 0);
        assert_eq!(strength("abc"), 1);
        assert_eq!(strength("abcDEF12!"), 4);
    }
}
