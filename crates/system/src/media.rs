//! Media players on the session bus (MPRIS): which are playing, pausing
//! and playing them as headphones' ear detection wants, and the media
//! keys' commands, each sent to the player it is for (`Remote`).

use std::{collections::HashMap, time::Duration};

use futures_lite::StreamExt as _;
use zbus::blocking::Connection;
use zvariant::OwnedValue;

use crate::{Result, bus};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

/// Every player's bus name.
pub fn players() -> Result<Vec<String>> {
    names(bus::session()?)
}

fn names(conn: &Connection) -> Result<Vec<String>> {
    let names: Vec<String> = bus::call(conn, DBUS, DBUS_PATH, DBUS, "ListNames", &())?;
    Ok(names.into_iter().filter(|n| n.starts_with(PREFIX)).collect())
}

/// The players playing now.
pub fn playing() -> Result<Vec<String>> {
    let c = bus::session()?;
    Ok(players()?.into_iter().filter(|p| bus::property::<String>(c, p, PATH, PLAYER, "PlaybackStatus").is_ok_and(|s| s == "Playing")).collect())
}

pub fn pause(player: &str) -> Result<()> {
    bus::call::<_, ()>(bus::session()?, player, PATH, PLAYER, "Pause", &())
}

pub fn play(player: &str) -> Result<()> {
    bus::call::<_, ()>(bus::session()?, player, PATH, PLAYER, "Play", &())
}

/// What a media key asks of a player: the MPRIS method of the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

impl Command {
    fn method(self) -> &'static str {
        match self {
            Command::PlayPause => "PlayPause",
            Command::Play => "Play",
            Command::Pause => "Pause",
            Command::Stop => "Stop",
            Command::Next => "Next",
            Command::Previous => "Previous",
        }
    }
}

/// How long a player has to answer a media key's questions and its
/// command. The session connection's 10 s would hold every key after
/// it behind a player that hangs.
const ANSWER: Duration = Duration::from_secs(2);

/// The most players `Played` remembers. A player is forgotten when it
/// leaves the bus, but only at the next key, so a browser restarted
/// again and again with no key pressed would otherwise add one each time.
const REMEMBERED: usize = 64;

/// Sends the media keys' commands to the player each is for, on a
/// thread of its own: a player playing before one that isn't, and of
/// those the one that started or stopped playing last, or had the last
/// key. So the play key resumes what it paused, and a player started
/// since takes the keys over. The players' own signals say when each
/// started or stopped, so a player started or paused with the mouse
/// counts too. Nothing polls, since the thread waits for a key or a
/// signal.
pub struct Remote {
    commands: async_channel::Sender<Command>,
}

impl Remote {
    /// On the session bus, on a connection of its own.
    pub fn session() -> Remote {
        Remote::start(|| zbus::blocking::connection::Builder::session()?.method_timeout(ANSWER).build())
    }

    /// On the bus `connect` reaches. It connects now, so that players are
    /// followed from the start, and again at the next key when it
    /// couldn't (a bus not up yet) or the bus has gone.
    pub fn start(connect: impl Fn() -> Result<Connection> + Send + 'static) -> Remote {
        let (commands, keys) = async_channel::unbounded();
        std::thread::Builder::new().name("media-keys".into()).spawn(move || serve(&connect, &keys)).expect("media keys thread");
        Remote { commands }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.try_send(command);
    }
}

/// What the thread waits for: a player's signal or a key (None: `Remote`
/// has gone).
enum Next {
    Signal(Option<zbus::Result<zbus::Message>>),
    Key(Option<Command>),
}

fn serve(connect: &dyn Fn() -> Result<Connection>, keys: &async_channel::Receiver<Command>) {
    let mut link = Link::open(connect);
    loop {
        let next = match &mut link {
            // (A signal first, if both are there.)
            Some(l) => futures_lite::future::block_on(futures_lite::future::or(async { Next::Signal(l.signals.next().await) }, async { Next::Key(keys.recv().await.ok()) })),
            None => Next::Key(keys.recv_blocking().ok()),
        };
        match next {
            Next::Signal(Some(Ok(msg))) => {
                if let Some(l) = &mut link {
                    l.heard(&msg);
                }
            }
            Next::Signal(Some(Err(_))) => {}
            // The bus has gone, so the thread connects again at the next
            // key.
            Next::Signal(None) => link = None,
            Next::Key(None) => break,
            Next::Key(Some(command)) => {
                if link.is_none() {
                    link = Link::open(connect);
                }
                if let Some(l) = &mut link
                    && let Err(e) = l.send(command)
                {
                    tracing::warn!("media key {command:?}: the session bus didn't answer ({e})");
                    if let Some(l) = link.take() {
                        let _ = l.conn.close();
                    }
                }
            }
        }
    }
    // (The signals end with the connection.)
    if let Some(l) = link {
        let _ = l.conn.close();
    }
}

/// A connection to the bus, the players' signals on it, and what they
/// have said.
struct Link {
    conn: Connection,
    signals: zbus::MessageStream,
    played: Played,
}

impl Link {
    fn open(connect: &dyn Fn() -> Result<Connection>) -> Option<Link> {
        let open = || -> Result<Link> {
            let conn = connect()?;
            let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).path(PATH)?.interface("org.freedesktop.DBus.Properties")?.member("PropertiesChanged")?.arg(0, PLAYER)?.build();
            // Subscribed before this returns, so nothing said after is
            // missed. A full queue holds up the connection, the replies
            // to this thread's own calls too (zbus drops nothing), so
            // there is room for many while a call waits.
            let signals = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(256))?.into_inner();
            Ok(Link { conn, signals, played: Played::default() })
        };
        open().map_err(|e| tracing::warn!("media keys: no session bus ({e})")).ok()
    }

    /// Takes what a player says of its playback, when its changed
    /// properties include it.
    fn heard(&mut self, msg: &zbus::Message) {
        let Some(sender) = msg.header().sender().map(ToString::to_string) else { return };
        let Ok((_, mut changed, invalidated)) = msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>() else { return };
        let status = match changed.remove("PlaybackStatus") {
            Some(v) => String::try_from(v).ok(),
            None if invalidated.iter().any(|p| p == "PlaybackStatus") => self.status(&sender),
            None => return,
        };
        if let Some(status) = status {
            self.played.saw(&sender, &status);
        }
    }

    fn status(&self, player: &str) -> Option<String> {
        bus::property::<String>(&self.conn, player, PATH, PLAYER, "PlaybackStatus").ok()
    }

    /// Sends `command` to the player it is for. It returns an error only
    /// when the bus itself fails; a player that fails is logged.
    fn send(&mut self, command: Command) -> Result<()> {
        // Each player once, by its connection (the name its signals come
        // from), with its status now.
        let mut players: Vec<(String, String)> = Vec::new();
        for name in names(&self.conn)? {
            let Ok(owner) = bus::call::<_, String>(&self.conn, DBUS, DBUS_PATH, DBUS, "GetNameOwner", &(name.as_str(),)) else { continue };
            if !players.iter().any(|(p, _)| *p == owner) {
                players.push((owner, String::new()));
            }
        }
        for (player, status) in &mut players {
            *status = self.status(player).unwrap_or_default();
        }
        // Every signal sent before those answers is queued by now, though
        // this thread may not have taken it yet. The changes they tell
        // count first, in order, and then the statuses just read.
        while let Some(Some(Ok(msg))) = futures_lite::future::block_on(futures_lite::future::poll_once(self.signals.next())) {
            self.heard(&msg);
        }
        self.played.keep(&players);
        for (player, status) in &players {
            self.played.saw(player, status);
        }
        let Some(player) = self.played.choose(&players) else {
            tracing::info!("media key {command:?}: no player");
            return Ok(());
        };
        self.played.chose(&player);
        if let Err(e) = bus::call::<_, ()>(&self.conn, &player, PATH, PLAYER, command.method(), &()) {
            tracing::warn!(%player, "media key {command:?}: {e}");
        }
        Ok(())
    }
}

/// When each player last started or stopped playing, or was sent a key,
/// by its connection's unique name: a count that goes up with each, and
/// whether it is playing.
#[derive(Default)]
struct Played {
    players: HashMap<String, (u64, bool)>,
    count: u64,
}

impl Played {
    /// What `player` says it is doing: counted when it starts or stops
    /// playing, and not when it says the same again.
    fn saw(&mut self, player: &str, status: &str) {
        let playing = status == "Playing";
        if self.players.get(player).is_some_and(|&(_, was)| was) == playing {
            return;
        }
        self.count += 1;
        self.players.insert(player.to_owned(), (self.count, playing));
        if self.players.len() > REMEMBERED
            && let Some(oldest) = self.players.iter().min_by_key(|(_, (when, _))| *when).map(|(p, _)| p.clone())
        {
            self.players.remove(&oldest);
        }
    }

    /// A key went to `player`: the next one goes to it too, unless
    /// another starts playing first.
    fn chose(&mut self, player: &str) {
        self.count += 1;
        self.players.entry(player.to_owned()).or_insert((0, false)).0 = self.count;
    }

    /// Forgets the players no longer on the bus.
    fn keep(&mut self, players: &[(String, String)]) {
        self.players.retain(|p, _| players.iter().any(|(q, _)| q == p));
    }

    /// The player a key is for: one playing, else one that played; the
    /// latest of those; else one paused, which has something to resume.
    fn choose(&self, players: &[(String, String)]) -> Option<String> {
        let when = |p: &str| self.players.get(p).map_or(0, |&(when, _)| when);
        players.iter().max_by_key(|(p, status)| (status == "Playing", when(p), status == "Paused")).map(|(p, _)| p.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, mpsc};

    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// A stand-in player: says what it was asked, and plays as the test
    /// says (a key doesn't change it).
    struct Player {
        name: &'static str,
        asked: mpsc::Sender<(&'static str, &'static str)>,
        status: Mutex<&'static str>,
    }

    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl Player {
        fn play_pause(&self) {
            let _ = self.asked.send((self.name, "PlayPause"));
        }

        fn next(&self) {
            let _ = self.asked.send((self.name, "Next"));
        }

        fn previous(&self) {
            let _ = self.asked.send((self.name, "Previous"));
        }

        #[zbus(property)]
        fn playback_status(&self) -> String {
            (*self.status.lock().unwrap()).to_owned()
        }
    }

    fn player(address: &str, name: &'static str, status: &'static str, asked: &mpsc::Sender<(&'static str, &'static str)>) -> Connection {
        let player = Player { name, asked: asked.clone(), status: Mutex::new(status) };
        zbus::blocking::connection::Builder::address(address).unwrap().name(format!("{PREFIX}{name}")).unwrap().serve_at(PATH, player).unwrap().build().unwrap()
    }

    /// `conn`'s player now says `status`, as a player started or paused
    /// with the mouse does. Once the bus has answered `conn` after it, the
    /// bus has passed the signal on (it reads each connection in order).
    fn plays(conn: &Connection, status: &'static str) {
        let iface = conn.object_server().interface::<_, Player>(PATH).unwrap();
        *iface.get().status.lock().unwrap() = status;
        zbus::block_on(iface.get().playback_status_changed(iface.signal_emitter())).unwrap();
        let _: String = bus::call(conn, DBUS, DBUS_PATH, DBUS, "GetId", &()).unwrap();
    }

    /// The media keys go to the player playing, or else to the one that
    /// played last, so the play key resumes what it paused, and a player
    /// played and paused with the mouse in between counts too. Players
    /// are two stand-ins on a bus of the test's own.
    #[test]
    fn a_key_goes_to_the_player_playing_or_else_the_one_that_played_last() {
        let (done, finished) = mpsc::channel();
        let test = std::thread::spawn(move || {
            let dir = crate::test_dir::with_limit("mpris-", 103);
            let address = format!("unix:path={}", dir.path().join("bus").display());
            std::thread::scope(|scope| {
                let (stop, stopped) = async_channel::bounded::<()>(1);
                let (listening, ready) = mpsc::channel();
                let socket = &address;
                scope.spawn(move || {
                    async_io::block_on(async {
                        let mut bus = olo_bus::bus::Bus::for_address(Some(socket)).await.unwrap();
                        listening.send(()).unwrap();
                        futures_lite::future::or(bus.run(), async {
                            let _ = stopped.recv().await;
                            Ok(())
                        })
                        .await
                        .unwrap();
                        bus.cleanup().await.unwrap();
                    });
                });
                ready.recv().expect("private bus startup");

                let (asked, heard) = mpsc::channel();
                let a = player(&address, "a", "Paused", &asked);
                let b = player(&address, "b", "Stopped", &asked);
                let to = address.clone();
                let remote = Remote::start(move || zbus::blocking::connection::Builder::address(to.as_str())?.build());
                let press = |command| {
                    remote.send(command);
                    heard.recv().unwrap()
                };

                assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "with none played yet, the one paused");
                plays(&b, "Playing");
                assert_eq!(press(Command::Next), ("b", "Next"), "the one playing");
                plays(&a, "Playing");
                assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "of two playing, the one that started last");
                plays(&a, "Paused");
                assert_eq!(press(Command::PlayPause), ("b", "PlayPause"), "the one playing, over one paused since");
                plays(&b, "Paused");
                assert_eq!(press(Command::PlayPause), ("b", "PlayPause"), "the one the key paused resumes");
                plays(&a, "Playing");
                plays(&a, "Paused");
                assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "the one played and paused with the mouse since");
                a.release_name(format!("{PREFIX}a")).unwrap();
                assert_eq!(press(Command::Previous), ("b", "Previous"), "the one left when the other has gone");

                drop(remote);
                drop((a, b));
                // (The bus stops as `stop` goes, a failed assertion's
                // unwinding too.)
                drop(stop);
            });
            let _ = done.send(());
        });
        match finished.recv_timeout(HANG_GUARD) {
            Ok(()) => test.join().unwrap(),
            Err(mpsc::RecvTimeoutError::Disconnected) => std::panic::resume_unwind(test.join().unwrap_err()),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("hit the hang guard ({HANG_GUARD:?}) on the private bus"),
        }
    }
}
