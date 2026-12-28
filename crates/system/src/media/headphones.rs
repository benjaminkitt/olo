//! Bluetooth headphones told whether music plays, and their play and
//! pause sent to the player (AVRCP, through BlueZ). Headphones with a
//! wear sensor pause music when taken off only if they are told it
//! plays, and BlueZ tells them only of a player registered with it. With
//! none registered, a Bowers & Wilkins Px8 sent nothing when taken off
//! (2026-12-26).
//!
//! The thread registers one player with each adapter's `Media1`
//! (`RegisterPlayer`), saying what the player a media key would reach
//! says of its playback (`Link::playback`). BlueZ sends the headphones'
//! play, pause, stop, next and previous to it as MPRIS calls, which go to
//! the players' thread as the keys' commands do. BlueZ forgets the player
//! when this connection closes, and it is registered again when BlueZ
//! starts again or an adapter comes.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_lite::StreamExt as _;
use zbus::blocking::Connection;
use zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::{Command, Connect, Status};
use crate::{Result, bluetooth, bus};

const BLUEZ: &str = "org.bluez";
const MEDIA: &str = "org.bluez.Media1";
const OBJECTS: &str = "org.freedesktop.DBus.ObjectManager";
/// The player's object on this connection.
pub(super) const PATH: &str = "/com/olodesktop/bluez/player";

/// The headphones' thread, as `Remote` holds it. Dropped, nothing that
/// headphones send reaches a player from that moment. The thread may be
/// waiting for BlueZ's answer then. It ends after that, and its connection
/// with it, which BlueZ takes as the player gone.
pub(super) struct Worker {
    statuses: async_channel::Sender<Status>,
    active: Arc<AtomicBool>,
}

impl Worker {
    /// Registers a player that says `now` first. None when the system gives
    /// it no thread.
    pub(super) fn start(connect: Connect, commands: async_channel::Sender<Command>, now: Status) -> Option<Worker> {
        let (to, statuses) = async_channel::unbounded();
        let active = Arc::new(AtomicBool::new(true));
        let given = Given { status: Mutex::new(now), commands, active: active.clone() };
        let thread = std::thread::Builder::new().name("headphones".into()).spawn(move || serve(&*connect, given, &statuses));
        thread.map_err(|e| tracing::warn!("headphones: no thread ({e})")).ok()?;
        Some(Worker { statuses: to, active })
    }

    /// Never waits.
    pub(super) fn say(&self, status: Status) {
        let _ = self.statuses.try_send(status);
    }

    /// Whether its thread is still there. It ends by itself when it can't
    /// reach the system bus, or the bus goes.
    pub(super) fn running(&self) -> bool {
        !self.statuses.is_closed()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.active.store(false, Ordering::SeqCst);
    }
}

/// The player BlueZ is given. What it is asked to do goes to the players'
/// thread; it never waits.
struct Given {
    status: Mutex<Status>,
    commands: async_channel::Sender<Command>,
    /// Its `Worker` is still held.
    active: Arc<AtomicBool>,
}

impl Given {
    fn active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn asked(&self, command: Command) {
        if !self.active() {
            return tracing::info!("headphones: {command:?} dropped: turned off");
        }
        tracing::info!("headphones: {command:?}");
        if let Err(e) = self.commands.try_send(command) {
            tracing::info!("headphones: {command:?} dropped: {e}");
        }
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Given {
    fn play(&self) {
        self.asked(Command::Play);
    }

    fn pause(&self) {
        self.asked(Command::Pause);
    }

    fn play_pause(&self) {
        self.asked(Command::PlayPause);
    }

    fn stop(&self) {
        self.asked(Command::Stop);
    }

    fn next(&self) {
        self.asked(Command::Next);
    }

    fn previous(&self) {
        self.asked(Command::Previous);
    }

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        self.status.lock().unwrap().name()
    }

    // (BlueZ sends a command on only where these say it may.)
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }
}

/// What the thread waits for.
enum Next {
    /// What the players' thread says now (None: turned off).
    Status(Option<Status>),
    /// BlueZ started again, or an adapter came.
    Bluez(Option<zbus::Result<zbus::Message>>),
}

/// Registers `given` while `statuses` is open, saying each status it gives.
fn serve(connect: &dyn Fn() -> Result<Connection>, given: Given, statuses: &async_channel::Receiver<Status>) {
    let open = || -> Result<(Connection, futures_lite::stream::Or<zbus::MessageStream, zbus::MessageStream>)> {
        let conn = connect()?;
        conn.object_server().at(PATH, given)?;
        // Subscribed before the adapters are asked for, so that one that
        // comes meanwhile is registered too.
        let restarted =
            zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender("org.freedesktop.DBus")?.interface("org.freedesktop.DBus")?.member("NameOwnerChanged")?.arg(0, BLUEZ)?.build();
        let added = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(BLUEZ)?.interface(OBJECTS)?.member("InterfacesAdded")?.build();
        let restarted = zbus::blocking::MessageIterator::for_match_rule(restarted, &conn, Some(64))?.into_inner();
        let added = zbus::blocking::MessageIterator::for_match_rule(added, &conn, Some(64))?.into_inner();
        Ok((conn, futures_lite::stream::or(restarted, added)))
    };
    let (conn, mut bluez) = match open() {
        Ok(opened) => opened,
        Err(e) => return tracing::warn!("headphones: no system bus ({e})"),
    };
    register_all(&conn);
    loop {
        // (Turned off first, if both are there.)
        let next = futures_lite::future::block_on(futures_lite::future::or(async { Next::Status(statuses.recv().await.ok()) }, async { Next::Bluez(bluez.next().await) }));
        match next {
            Next::Status(None) => break,
            Next::Status(Some(mut status)) => {
                // (Only the newest counts.)
                while let Ok(newer) = statuses.try_recv() {
                    status = newer;
                }
                say(&conn, status);
            }
            Next::Bluez(None) => {
                tracing::warn!("headphones: the system bus has gone");
                break;
            }
            Next::Bluez(Some(Ok(msg))) => heard(&conn, &msg),
            Next::Bluez(Some(Err(_))) => {}
        }
    }
    let _ = conn.close();
}

/// What BlueZ's signal `msg` asks of the player: to be registered again,
/// with every adapter when BlueZ has started again, or with one that has
/// come.
fn heard(conn: &Connection, msg: &zbus::Message) {
    if msg.header().member().is_some_and(|m| m == "NameOwnerChanged") {
        if msg.body().deserialize::<(String, String, String)>().is_ok_and(|(_, _, owner)| !owner.is_empty()) {
            register_all(conn);
        }
        return;
    }
    if let Ok((adapter, interfaces)) = msg.body().deserialize::<(OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>)>()
        && interfaces.contains_key(MEDIA)
    {
        register(conn, &[adapter]);
    }
}

/// With every adapter BlueZ has. The bus isn't to start a BlueZ that is
/// stopped: the player is registered when BlueZ starts.
fn register_all(conn: &Connection) {
    match bluetooth::objects_if_running(conn) {
        Ok(Some(objects)) => register(conn, &objects.into_iter().filter(|(_, interfaces)| interfaces.contains_key(MEDIA)).map(|(adapter, _)| adapter).collect::<Vec<_>>()),
        Ok(None) => {}
        Err(e) => tracing::warn!("headphones: BlueZ doesn't say which adapters it has ({e})"),
    }
}

/// With each of `adapters`, as stopped, and then its status is said if it
/// is another. BlueZ tells headphones that are connected already of a
/// change, and not of the status a player is registered with, so with
/// music on they would take it for stopped until the next pause. BlueZ may
/// have stopped since it named them, and isn't started for this either.
fn register(conn: &Connection, adapters: &[OwnedObjectPath]) {
    let Ok(given) = conn.object_server().interface::<_, Given>(PATH) else { return };
    for adapter in adapters {
        // (Each answer may take a while.)
        if !given.get().active() {
            return;
        }
        let yes = || Value::from(true);
        let properties =
            HashMap::from([("PlaybackStatus", Value::from(Status::Stopped.name())), ("CanControl", yes()), ("CanPlay", yes()), ("CanPause", yes()), ("CanGoNext", yes()), ("CanGoPrevious", yes())]);
        match bus::call_if_running::<_, ()>(conn, BLUEZ, adapter.as_str(), MEDIA, "RegisterPlayer", &(ObjectPath::from_static_str_unchecked(PATH), properties)) {
            Ok(Some(())) => tracing::info!("headphones: registered with {adapter}"),
            Ok(None) => return,
            Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.bluez.Error.AlreadyExists" => {}
            Err(e) => tracing::warn!("headphones: registering with {adapter}: {e}"),
        }
    }
    let status = *given.get().status.lock().unwrap();
    if status != Status::Stopped {
        say(conn, status);
    }
}

/// Says `status`, unless turned off: BlueZ follows the player's
/// `PropertiesChanged`, and tells the headphones.
fn say(conn: &Connection, status: Status) {
    let Ok(given) = conn.object_server().interface::<_, Given>(PATH) else { return };
    if !given.get().active() {
        return;
    }
    *given.get().status.lock().unwrap() = status;
    if let Err(e) = zbus::block_on(given.get().playback_status_changed(given.signal_emitter())) {
        tracing::warn!("headphones: saying {}: {e}", status.name());
    }
}
