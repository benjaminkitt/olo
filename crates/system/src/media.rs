//! Media players on the session bus (MPRIS): which are playing, pausing
//! and playing them as headphones' ear detection wants, and the media
//! keys' commands, each sent to the player it is for (`Remote`), as are
//! Bluetooth headphones' play and pause (`headphones`).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

use futures_lite::StreamExt as _;
use zbus::{blocking::Connection, message::Sequence};
use zvariant::OwnedValue;

use crate::{Result, bus};

mod headphones;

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

/// A player that was playing when a bud came out. Keep the connection
/// too. A replacement player can claim the same MPRIS name and a new
/// bus can even assign the same unique name.
pub struct Playing {
    connection: Connection,
    owner: String,
    name: String,
}

impl Playing {
    // A player may have changed while another one was answering.
    // Keep using the connection and owner that reported the playback.
    fn status(&self) -> Result<String> {
        let status = bus::property(&self.connection, &self.owner, PATH, PLAYER, "PlaybackStatus")?;
        // A player can release its last MPRIS name while replying and
        // keep using its bus connection for the rest of the app.
        let owns = |name: &str| bus::call::<_, String>(&self.connection, DBUS, DBUS_PATH, DBUS, "GetNameOwner", &(name,)).is_ok_and(|owner| owner == self.owner);
        if owns(&self.name) || names(&self.connection)?.iter().any(|name| name != &self.name && owns(name)) {
            Ok(status)
        } else {
            Err(zbus::Error::Failure("the player no longer has a media player name".into()))
        }
    }

    pub fn pause(&self) -> Result<()> {
        if self.status()? != "Playing" {
            return Err(zbus::Error::Failure("the player is no longer playing".into()));
        }
        bus::call(&self.connection, &self.owner, PATH, PLAYER, "Pause", &())
    }

    pub fn play(&self) -> Result<()> {
        if self.status()? == "Paused" {
            bus::call::<_, ()>(&self.connection, &self.owner, PATH, PLAYER, "Play", &())?;
        }
        Ok(())
    }
}

/// Players to pause now and resume later, once per connection.
pub fn playing_now() -> Result<Vec<Playing>> {
    playing_on(bus::session()?)
}

fn playing_on(c: &Connection) -> Result<Vec<Playing>> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for name in names(c)? {
        // The sender of the answer is the player whose status we read.
        // Looking up the name afterward might already find another one.
        let Ok(reply) = c.call_method(Some(name.as_str()), PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(PLAYER, "PlaybackStatus")) else { continue };
        let status = reply.body().deserialize::<OwnedValue>().ok().and_then(|value| String::try_from(value).ok());
        if status.as_deref() == Some("Playing")
            && let Some(owner) = reply.header().sender()
            && seen.insert(owner.to_string())
        {
            found.push(Playing { connection: c.clone(), owner: owner.to_string(), name });
        }
    }
    Ok(found)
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

/// How long a player that didn't answer the last time has, so that only
/// the first key waits `ANSWER` for a player that hangs. One that hangs no
/// more answers well within it.
const ANSWER_AGAIN: Duration = Duration::from_millis(100);

/// How many players get the shorter timeout on the next key.
const MAX_SILENT: usize = 64;

/// The most keys that wait while a player takes its time. The thread
/// takes a key in a few milliseconds, so only a player that hangs lets
/// them gather, and a key past these does nothing.
const WAITING: usize = 8;

/// The most times in a row players are asked for a change they announced
/// without its value. One that announces a change each time it is asked
/// would keep the thread busy for good.
const ROUNDS: usize = 8;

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
    playback: Arc<Mutex<Playback>>,
    /// How the headphones' thread reaches BlueZ.
    bluez: Connect,
}

/// How a thread connects to its bus. The players' thread connects again
/// after the bus has gone. The headphones' thread ends with its bus.
type Connect = Arc<dyn Fn() -> Result<Connection> + Send + Sync>;

impl Remote {
    /// The players on the session bus, each thread on a connection of its
    /// own, and BlueZ on the system bus.
    pub fn session() -> Option<Remote> {
        let players = || zbus::blocking::connection::Builder::session()?.method_timeout(ANSWER).build();
        let bluez = || zbus::blocking::connection::Builder::system()?.method_timeout(ANSWER).build();
        Remote::on(Arc::new(players), Arc::new(bluez))
    }

    /// The players, and BlueZ, on the bus `connect` reaches. It connects
    /// now, so that players are followed from the start, and again at the
    /// next key when it couldn't (a bus not up yet) or the bus has gone.
    /// None when the system gives it no thread.
    pub fn start(connect: impl Fn() -> Result<Connection> + Send + Sync + 'static) -> Option<Remote> {
        let connect: Connect = Arc::new(connect);
        Remote::on(connect.clone(), connect)
    }

    fn on(players: Connect, bluez: Connect) -> Option<Remote> {
        let (commands, keys) = async_channel::bounded(WAITING);
        let playback = Arc::new(Mutex::new(Playback::default()));
        let said = playback.clone();
        let thread = std::thread::Builder::new().name("media-keys".into()).spawn(move || serve(&*players, &keys, &said));
        thread.map_err(|e| tracing::warn!("media keys: no thread ({e})")).ok()?;
        Some(Remote { commands, playback, bluez })
    }

    /// Never waits.
    pub fn send(&self, command: Command) {
        if let Err(e) = self.commands.try_send(command) {
            tracing::info!("media key {command:?} dropped: {e}");
        }
    }

    /// Whether Bluetooth headphones are told whether a player plays, and
    /// their play and pause sent to it as the keys' are, so that
    /// headphones with a wear sensor pause it when taken off and play it
    /// again when put back on (`headphones`). Turned off, they reach no
    /// player from that moment. Turned on while it is on, it is tried again
    /// if it had failed. Never waits.
    pub fn headphones(&mut self, on: bool) {
        let mut playback = self.playback.lock().unwrap();
        if !on {
            playback.to = None;
        } else if !playback.to.as_ref().is_some_and(headphones::Worker::running) {
            playback.to = headphones::Worker::start(self.bluez.clone(), self.commands.clone(), playback.now);
        }
    }
}

impl Drop for Remote {
    /// The headphones' thread ends too. It sends the players' thread its
    /// commands, which would keep that thread waiting for them.
    fn drop(&mut self) {
        self.playback.lock().unwrap().to = None;
    }
}

/// What the players' thread last said of their playback, and the
/// headphones' thread that hears it while there is one.
#[derive(Default)]
struct Playback {
    now: Status,
    to: Option<headphones::Worker>,
}

impl Playback {
    fn put(&mut self, now: Status) {
        if now == self.now {
            return;
        }
        self.now = now;
        if let Some(to) = &self.to {
            to.say(now);
        }
    }
}

/// What the thread waits for: a player's signal or a key (None: `Remote`
/// has gone).
enum Next {
    Signal(Option<zbus::Result<zbus::Message>>),
    Key(Option<Command>),
}

fn serve(connect: &dyn Fn() -> Result<Connection>, keys: &async_channel::Receiver<Command>, playback: &Mutex<Playback>) {
    let mut link = Link::open(connect);
    loop {
        playback.lock().unwrap().put(link.as_ref().map_or(Status::Stopped, Link::playback));
        let next = match &mut link {
            // (A signal first, if both are there.)
            Some(l) => futures_lite::future::block_on(futures_lite::future::or(async { Next::Signal(l.signals.next().await) }, async { Next::Key(keys.recv().await.ok()) })),
            None => Next::Key(keys.recv_blocking().ok()),
        };
        match next {
            Next::Signal(Some(Ok(msg))) => {
                if let Some(l) = &mut link {
                    l.hear(told(&msg).into_iter().collect(), Vec::new());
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
    /// Their changes, and players coming to the bus and leaving it.
    signals: futures_lite::stream::Or<zbus::MessageStream, zbus::MessageStream>,
    /// Each player's name on the bus, and the connection that has it. A
    /// connection may have several, and is a player while it has one:
    /// nothing it says before or after counts. The other fields know the
    /// players by their connection, the name their signals come from.
    owners: BTreeMap<String, String>,
    played: Played,
    /// What each player said of its playback last.
    now: HashMap<String, Status>,
    /// The players that didn't answer in time when last asked. They get no
    /// key and `ANSWER_AGAIN` the next time, until they answer or signal
    /// that they play or stop.
    silent: HashSet<String>,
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
            let changes = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(256))?.into_inner();
            // A player that leaves while it plays says nothing more, and
            // headphones told that it plays would play another when put
            // back on. One that comes may play already (`named`).
            let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(DBUS)?.interface(DBUS)?.member("NameOwnerChanged")?.arg0ns(PREFIX.trim_end_matches('.'))?.build();
            let names = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(256))?.into_inner();
            let signals = futures_lite::stream::or(changes, names);
            let mut link = Link { conn, signals, owners: BTreeMap::new(), played: Played::default(), now: HashMap::new(), silent: HashSet::new() };
            // What plays already counts too (app_server was reloaded with
            // music on): paused before the first key, it is still the one
            // that played last.
            link.look()?;
            Ok(link)
        };
        open().map_err(|e| tracing::warn!("media keys: no session bus ({e})")).ok()
    }

    /// Asks `ask` for their status and takes the players' signals too, from
    /// `first` on. All of it counts in the order it reached this connection:
    /// an answer is older than the signals that came while another player
    /// was slow to give its own, and a player may give up its name between
    /// the two. A player that announces a change without its value, or that
    /// has just come, is asked as well. This returns the players that
    /// answered, with their status now.
    fn hear(&mut self, first: Vec<Said>, ask: Vec<String>) -> HashMap<String, Status> {
        self.hear_with(first, ask, Self::ask)
    }

    fn hear_with(&mut self, first: Vec<Said>, mut ask: Vec<String>, mut query: impl FnMut(&Self, &[String]) -> Vec<(String, Answer)>) -> HashMap<String, Status> {
        let mut said = first;
        let mut answered = HashMap::new();
        let mut timed_out = HashSet::new();
        for _ in 0..ROUNDS {
            let mut silent = Vec::new();
            for (player, answer) in query(self, &ask) {
                match answer {
                    Answer::Is(at, status) => said.push(Said { at, what: What::Answer(player, status) }),
                    Answer::Silent => {
                        tracing::warn!(%player, "a media player didn't answer in time");
                        answered.remove(&player);
                        silent.push(player);
                    }
                }
            }
            // (Every signal sent before those answers is queued by now.)
            while let Some(Some(Ok(msg))) = futures_lite::future::block_on(futures_lite::future::poll_once(self.signals.next())) {
                said.extend(told(&msg));
            }
            said.sort_by_key(|s| s.at);
            let mut refresh = HashMap::new();
            for Said { what, .. } in said.drain(..) {
                match what {
                    What::Name { name, left, came } => {
                        let joining = !came.is_empty() && !self.has_a_name(&came);
                        if self.named(name, &left, &came) {
                            answered.remove(&left);
                            refresh.remove(&left);
                        }
                        // It may play already and say nothing more. (Firefox
                        // says "Playing" before it is on the bus, so nobody
                        // hears it.)
                        if joining {
                            refresh.insert(came, Refresh::NewPlayer);
                        }
                    }
                    What::Answer(player, _) | What::Signal(player, _) if !self.has_a_name(&player) => {}
                    What::Answer(player, status) => {
                        self.silent.remove(&player);
                        refresh.remove(&player);
                        if let Some(status) = status {
                            self.says(&player, status);
                            answered.insert(player, status);
                        } else {
                            tracing::info!(%player, "a media player doesn't say whether it plays");
                            self.now.remove(&player);
                            answered.remove(&player);
                        }
                    }
                    What::Signal(player, Some(status)) => {
                        self.silent.remove(&player);
                        self.says(&player, status);
                        if let Some(now) = answered.get_mut(&player) {
                            *now = status;
                        }
                        if matches!(refresh.get(&player), Some(Refresh::Invalidated)) {
                            refresh.remove(&player);
                        }
                    }
                    What::Signal(player, None) => {
                        self.now.remove(&player);
                        refresh.entry(player).or_insert(Refresh::Invalidated);
                    }
                }
            }
            // A later round may bring a fresh value for the headphones,
            // but the player has missed this key.
            for player in silent {
                self.now.remove(&player);
                if self.silent.len() < MAX_SILENT && self.has_a_name(&player) {
                    self.silent.insert(player.clone());
                }
                timed_out.insert(player);
            }
            // A player that timed out gets no more questions this time,
            // even if it invalidates its status while another answers.
            ask.clear();
            ask.extend(refresh.into_keys().filter(|p| !timed_out.contains(p)));
            if ask.is_empty() {
                break;
            }
        }
        // At the round limit the last answers are already out of date.
        for player in ask {
            answered.remove(&player);
            self.now.remove(&player);
        }
        answered
    }

    /// The player's name `name` has passed from the connection `left` to
    /// `came` (either is empty for none). Returns whether `left` has no
    /// other, so that it is a player no more and is forgotten.
    fn named(&mut self, name: String, left: &str, came: &str) -> bool {
        if came.is_empty() {
            self.owners.remove(&name);
        } else {
            self.owners.insert(name, came.to_owned());
        }
        if left.is_empty() || self.has_a_name(left) {
            return false;
        }
        self.played.forget(left);
        self.now.remove(left);
        self.silent.remove(left);
        true
    }

    fn says(&mut self, player: &str, status: Status) {
        self.played.saw(player, status);
        self.now.insert(player.to_owned(), status);
    }

    fn has_a_name(&self, connection: &str) -> bool {
        self.owners.values().any(|owner| owner == connection)
    }

    /// What each of `players` answers. All are asked at once, so several
    /// that hang take no longer than one.
    fn ask(&self, players: &[String]) -> Vec<(String, Answer)> {
        let mut asked: Vec<_> = players.iter().map(|p| (p, Box::pin(status(self.conn.inner(), p, self.silent.contains(p))))).collect();
        let mut answers = Vec::new();
        futures_lite::future::block_on(std::future::poll_fn(|cx| {
            asked.retain_mut(|(player, asked)| match asked.as_mut().poll(cx) {
                Poll::Ready(answer) => {
                    answers.push((player.clone(), answer));
                    false
                }
                Poll::Pending => true,
            });
            if asked.is_empty() { Poll::Ready(()) } else { Poll::Pending }
        }));
        answers
    }

    /// Every player that answers, by its connection, with its status now,
    /// which `played` then knows too. One that took a name while the others
    /// were asked is among them, and one that gave up its last isn't. An
    /// error is the bus's own.
    fn look(&mut self) -> Result<Vec<(String, Status)>> {
        let mut owners = BTreeMap::new();
        for name in names(&self.conn)? {
            match bus::call::<_, String>(&self.conn, DBUS, DBUS_PATH, DBUS, "GetNameOwner", &(name.as_str(),)) {
                Ok(owner) => _ = owners.insert(name, owner),
                // (Given up since the list was made.)
                Err(zbus::Error::MethodError(..)) => {}
                Err(e) => return Err(e),
            }
        }
        // (The names' signals from before these answers are still queued.
        // `hear` goes through them, and forgets who has left. The last one
        // of each name says who has it now, so the map ends up the same.)
        self.owners = owners;
        let players: HashSet<String> = self.owners.values().cloned().collect();
        let answered = self.hear(Vec::new(), players.into_iter().collect());
        Ok(self.owners.values().filter_map(|p| answered.get(p).map(|status| (p.clone(), *status))).collect())
    }

    /// What the player a command would go to says of its playback:
    /// Playing if any plays. A player that hangs gets no command, so what
    /// it said last doesn't count.
    fn playback(&self) -> Status {
        let players: Vec<(String, Status)> = self.now.iter().map(|(p, status)| (p.clone(), *status)).collect();
        self.played.choose(&players).map_or(Status::Stopped, |(_, status)| status)
    }

    /// Sends `command` to the player it is for. It returns an error only
    /// when the bus itself fails; a player that fails is logged.
    fn send(&mut self, command: Command) -> Result<()> {
        let players = self.look()?;
        let Some((player, status)) = self.played.choose(&players) else {
            tracing::info!("media key {command:?}: no player");
            return Ok(());
        };
        match bus::call::<_, ()>(&self.conn, &player, PATH, PLAYER, command.method(), &()) {
            Ok(()) => self.played.chose(&player),
            Err(e) => {
                tracing::warn!(%player, "media key {command:?}: {e}");
                // The next key goes to another player if this one won't
                // play. One that didn't answer in time may play all the
                // same, and says so itself.
                if status != Status::Playing && matches!(command, Command::PlayPause | Command::Play) && !timed_out(&e) {
                    self.played.refused(&player);
                }
            }
        }
        Ok(())
    }
}

/// What a player says of its playback (`PlaybackStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Status {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Playing => "Playing",
            Status::Paused => "Paused",
            Status::Stopped => "Stopped",
        }
    }

    /// None for anything else than the three MPRIS has.
    fn of(value: OwnedValue) -> Option<Status> {
        match String::try_from(value).ok()?.as_str() {
            "Playing" => Some(Status::Playing),
            "Paused" => Some(Status::Paused),
            "Stopped" => Some(Status::Stopped),
            _ => None,
        }
    }
}

/// A player's answer when asked for its status.
enum Answer {
    /// What it answers, and where that came (`Said`). None is an error or
    /// something else: it has a player's name on the bus, and nothing there
    /// that plays.
    Is(Sequence, Option<Status>),
    /// It didn't answer in time, or the bus has gone.
    Silent,
}

/// What was said, and where it came among all this connection got.
struct Said {
    at: Sequence,
    what: What,
}

/// A new player must answer a Get before it can take a key. For an
/// established player a later value also settles an invalidation.
enum Refresh {
    NewPlayer,
    Invalidated,
}

enum What {
    /// A player's answer (`Answer::Is`).
    Answer(String, Option<Status>),
    /// A player's change of status, or None when it announced one without
    /// the value.
    Signal(String, Option<Status>),
    /// A player's name has passed from one connection to another (either is
    /// empty for none).
    Name { name: String, left: String, came: String },
}

/// What the signal `msg` tells of the players. None when it tells of
/// something else.
fn told(msg: &zbus::Message) -> Option<Said> {
    let at = msg.recv_position();
    if msg.header().member().is_some_and(|m| m == "NameOwnerChanged") {
        let (name, left, came) = msg.body().deserialize::<(String, String, String)>().ok()?;
        // (The rule takes the bare prefix too, which `names` leaves out.)
        return name.starts_with(PREFIX).then_some(Said { at, what: What::Name { name, left, came } });
    }
    let player = msg.header().sender()?.to_string();
    let (_, mut changed, invalidated) = msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>().ok()?;
    let status = match changed.remove("PlaybackStatus") {
        Some(value) => Some(Status::of(value)?),
        None if invalidated.iter().any(|p| p == "PlaybackStatus") => None,
        None => return None,
    };
    Some(Said { at, what: What::Signal(player, status) })
}

fn timed_out(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::InputOutput(e) if e.kind() == std::io::ErrorKind::TimedOut)
}

/// Asks `player` for its status. It has the connection's time for a call,
/// or `ANSWER_AGAIN` if it was `silent` the last time.
async fn status(conn: &zbus::Connection, player: &str, silent: bool) -> Answer {
    let ask = async {
        match conn.call_method(Some(player), PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(PLAYER, "PlaybackStatus")).await {
            Ok(reply) => Answer::Is(reply.recv_position(), reply.body().deserialize::<OwnedValue>().ok().and_then(Status::of)),
            Err(zbus::Error::MethodError(_, _, reply)) => Answer::Is(reply.recv_position(), None),
            Err(_) => Answer::Silent,
        }
    };
    if !silent {
        return ask.await;
    }
    futures_lite::future::or(ask, async {
        async_io::Timer::after(ANSWER_AGAIN).await;
        Answer::Silent
    })
    .await
}

/// When each player last started or stopped playing, or took a key, by its
/// connection's unique name: a count that goes up with each (-1 for one
/// that refused to play since), and whether it is playing.
#[derive(Default)]
struct Played {
    players: HashMap<String, (i64, bool)>,
    count: i64,
}

impl Played {
    /// What `player` says it is doing: counted when it starts or stops
    /// playing, and not when it says the same again.
    fn saw(&mut self, player: &str, status: Status) {
        let playing = status == Status::Playing;
        if self.players.get(player).is_some_and(|&(_, was)| was) == playing {
            return;
        }
        self.count += 1;
        self.put(player, self.count, playing);
    }

    /// Give the player that took a key priority unless it refused to play.
    fn chose(&mut self, player: &str) {
        // Accepting Stop says nothing about a player's ability to play.
        if matches!(self.players.get(player), Some((-1, _))) {
            return;
        }
        self.count += 1;
        self.put(player, self.count, self.players.get(player).is_some_and(|&(_, playing)| playing));
    }

    /// `player` was asked to play and answered with an error: it comes
    /// after every other until it plays.
    fn refused(&mut self, player: &str) {
        self.put(player, -1, false);
    }

    fn put(&mut self, player: &str, when: i64, playing: bool) {
        self.players.insert(player.to_owned(), (when, playing));
    }

    fn forget(&mut self, player: &str) {
        self.players.remove(player);
    }

    /// The player a key is for, with its status: one playing, else one that
    /// played; the latest of those; else one paused, which has something to
    /// resume.
    fn choose(&self, players: &[(String, Status)]) -> Option<(String, Status)> {
        let when = |p: &str| self.players.get(p).map_or(0, |&(when, _)| when);
        players.iter().max_by_key(|(p, status)| (*status == Status::Playing, when(p), *status == Status::Paused)).cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::time::Instant;

    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// Who was sent a command, and which.
    type Asked = (&'static str, &'static str);

    /// How a stand-in player answers.
    #[derive(Clone, Copy, PartialEq)]
    enum Does {
        Plays,
        /// It tells its status, and refuses every command.
        Refuses,
        /// Its name is on the bus, and the object that plays has gone.
        Fails,
        /// It answers nothing.
        Hangs,
    }

    /// A stand-in player. It says what it was asked, and plays as the test
    /// says (a key doesn't change it). It takes one call at a time, so its
    /// answer is on the bus before anything the test has it say after.
    struct Player {
        conn: Connection,
        /// While the test holds this, the player answers nothing.
        state: Arc<Mutex<(&'static str, Does)>>,
    }

    impl Player {
        fn serve(&self, name: &'static str, stage: &Stage) {
            let (conn, state) = (self.conn.clone(), self.state.clone());
            let (asked, question, read) = (stage.asked.clone(), stage.question.clone(), stage.read.clone());
            let calls = zbus::blocking::MessageIterator::from(&conn);
            std::thread::spawn(move || {
                for call in calls.flatten().filter(|m| m.message_type() == zbus::message::Type::MethodCall) {
                    let header = call.header();
                    let command = [Command::PlayPause, Command::Play, Command::Pause, Command::Stop, Command::Next, Command::Previous]
                        .map(Command::method)
                        .into_iter()
                        .find(|c| header.member().is_some_and(|m| m == *c));
                    let _ = match command {
                        Some(command) => asked.send((name, command)).is_ok(),
                        None => question.send(name).is_ok(),
                    };
                    let (status, does) = *state.lock().unwrap();
                    let _ = match (does, command) {
                        (Does::Hangs, _) => Ok(()),
                        (Does::Fails, _) => conn.reply_error(&header, "org.freedesktop.DBus.Error.UnknownObject", &"No such object"),
                        (Does::Refuses, Some(_)) => conn.reply_error(&header, "org.freedesktop.DBus.Error.NotSupported", &"Not now"),
                        (Does::Plays, Some(_)) => conn.reply(&header, &()),
                        (Does::Plays | Does::Refuses, None) => conn.reply(&header, &zvariant::Value::from(status)),
                    };
                    if command.is_none() {
                        let _ = read.send(name);
                    }
                }
            });
        }

        fn does(&self, does: Does) {
            self.state.lock().unwrap().1 = does;
        }

        /// It now says `status`, as a player started or paused with the
        /// mouse does.
        fn plays(&self, status: &'static str) {
            self.state.lock().unwrap().0 = status;
            self.changed(&HashMap::from([("PlaybackStatus", zvariant::Value::from(status))]), &[]);
        }

        /// It now has `status`, and says only that it changed.
        fn announces(&self, status: &'static str) {
            self.state.lock().unwrap().0 = status;
            self.changed(&HashMap::new(), &["PlaybackStatus"]);
        }

        /// Once the bus has answered it after the signal, the bus has passed
        /// the signal on (it reads each connection in order).
        fn changed(&self, changed: &HashMap<&str, zvariant::Value<'_>>, invalidated: &[&str]) {
            self.conn.emit_signal(None::<&str>, PATH, "org.freedesktop.DBus.Properties", "PropertiesChanged", &(PLAYER, changed, invalidated)).unwrap();
            let _: String = bus::call(&self.conn, DBUS, DBUS_PATH, DBUS, "GetId", &()).unwrap();
        }

        /// It has this name too now.
        fn takes(&self, name: &str) {
            self.conn.request_name(format!("{PREFIX}{name}")).unwrap();
        }

        fn leaves(&self, name: &str) {
            self.conn.release_name(format!("{PREFIX}{name}")).unwrap();
        }
    }

    /// A bus of the test's own, and what the players on it were asked.
    struct Stage {
        address: String,
        asked: mpsc::Sender<Asked>,
        heard: mpsc::Receiver<Asked>,
        /// Who was asked for its status, before it answers.
        question: mpsc::Sender<&'static str>,
        questions: mpsc::Receiver<&'static str>,
        /// Who has answered with its status.
        read: mpsc::Sender<&'static str>,
        reads: mpsc::Receiver<&'static str>,
    }

    impl Stage {
        /// A player that joins the bus with `status`.
        fn player(&self, name: &'static str, status: &'static str) -> Player {
            self.player_as(name, name, status)
        }

        /// One the test calls `known`, with the name `name` on the bus.
        fn player_as(&self, known: &'static str, name: &str, status: &'static str) -> Player {
            let conn = zbus::blocking::connection::Builder::address(self.address.as_str()).unwrap().build().unwrap();
            let player = Player { conn, state: Arc::new(Mutex::new((status, Does::Plays))) };
            player.serve(known, self);
            player.takes(name);
            player
        }

        fn remote(&self, answer: Duration) -> Remote {
            let address = self.address.clone();
            Remote::start(move || zbus::blocking::connection::Builder::address(address.as_str())?.method_timeout(answer).build()).unwrap()
        }

        fn link(&self) -> Link {
            Link::open(&|| zbus::blocking::connection::Builder::address(self.address.as_str())?.method_timeout(HANG_GUARD).build()).unwrap()
        }

        /// The next `n` players that have answered with their status.
        fn answered(&self, n: usize) -> Vec<&'static str> {
            let mut names: Vec<_> = (0..n).map(|_| self.reads.recv().unwrap()).collect();
            names.sort_unstable();
            names
        }

        /// The player `command` reaches.
        fn press(&self, remote: &Remote, command: Command) -> Asked {
            remote.send(command);
            self.heard.recv().unwrap()
        }
    }

    /// `test` with a bus of its own, ended by the hang guard at most.
    fn on_a_bus(test: impl FnOnce(&Stage) + Send + 'static) {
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
                let ((asked, heard), (question, questions), (read, reads)) = (mpsc::channel(), mpsc::channel(), mpsc::channel());
                test(&Stage { address: address.clone(), asked, heard, question, questions, read, reads });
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

    /// The media keys go to the player playing, or else to the one that
    /// played last, so the play key resumes what it paused, and a player
    /// played and paused with the mouse in between counts too. Players
    /// are two stand-ins on a bus of the test's own.
    #[test]
    fn a_key_goes_to_the_player_playing_or_else_the_one_that_played_last() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Paused");
            let b = stage.player("b", "Stopped");
            let remote = stage.remote(HANG_GUARD);
            let press = |command| stage.press(&remote, command);

            assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "with none played yet, the one paused");
            b.plays("Playing");
            assert_eq!(press(Command::Next), ("b", "Next"), "the one playing");
            a.plays("Playing");
            assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "of two playing, the one that started last");
            a.plays("Paused");
            assert_eq!(press(Command::PlayPause), ("b", "PlayPause"), "the one playing, over one paused since");
            b.plays("Paused");
            assert_eq!(press(Command::PlayPause), ("b", "PlayPause"), "the one the key paused resumes");
            a.plays("Playing");
            a.plays("Paused");
            assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "the one played and paused with the mouse since");
            a.leaves("a");
            assert_eq!(press(Command::Previous), ("b", "Previous"), "the one left when the other has gone");
        });
    }

    /// A player that was playing before the thread connected (app_server
    /// was reloaded with music on) and stopped with the mouse since is
    /// the one that played last. Before, the thread knew nothing of it,
    /// and the play key started another player.
    #[test]
    fn a_player_already_playing_at_the_start_counts() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let _b = stage.player("b", "Paused");
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"], "each asked at the start, before any key");
            a.plays("Stopped");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("a", "PlayPause"));
        });
    }

    /// A player that hangs (paused in Activity Monitor) gets no key, and
    /// the next player does. Before, it counted as the one that had just
    /// stopped, so it got every key until it left the bus.
    #[test]
    fn a_player_that_hangs_keeps_no_key_from_the_others() {
        // The one wait of the test, for an answer that never comes. The
        // other player has as long to give its own.
        const ANSWER: Duration = Duration::from_secs(10);
        on_a_bus(|stage| {
            let _b = stage.player("b", "Paused");
            let mut remote = stage.remote(ANSWER);
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"));
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            remote.headphones(true);
            bluez.until("Paused");

            // It says it plays, and answers nothing (but the question it
            // gets as it comes, so that the wait for it is one).
            assert_eq!(stage.answered(2), ["b", "b"]);
            let hung = stage.player("hung", "Paused");
            assert_eq!(stage.answered(1), ["hung"]);
            hung.does(Does::Hangs);
            hung.plays("Playing");
            bluez.until("Playing");

            for press in ["first", "second"] {
                assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the {press} key");
            }
            // (Told that it still plays, headphones put back on would have
            // played b, which nobody had paused.)
            assert_eq!(bluez.heard(), Heard::Says("Paused".into()), "headphones hear of the player that gets the keys");
        });
    }

    /// A player whose name is on the bus with nothing behind it, or that
    /// refuses to play, doesn't keep the keys from the next player. Before,
    /// its error counted as having just stopped, and each key it failed to
    /// take made it the first choice for the next.
    #[test]
    fn a_player_that_fails_keeps_no_key_from_the_others() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let _b = stage.player("b", "Paused");
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"]);
            a.does(Does::Fails);
            for press in ["first", "second"] {
                assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the {press} key, with a's object gone");
            }

            a.does(Does::Refuses);
            a.plays("Playing");
            a.plays("Paused");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("a", "PlayPause"), "the one that played last, which refuses");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the next key");
        });
    }

    #[test]
    fn accepting_stop_does_not_undo_a_refusal_to_play() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Paused");
            let mut link = stage.link();
            a.does(Does::Refuses);
            link.send(Command::Play).unwrap();
            a.does(Does::Plays);
            link.send(Command::Stop).unwrap();
            let _b = stage.player("b", "Paused");
            link.send(Command::Play).unwrap();
            a.plays("Playing");
            a.plays("Paused");
            link.send(Command::Play).unwrap();
            assert_eq!(stage.heard.try_iter().collect::<Vec<_>>(), [("a", "Play"), ("a", "Stop"), ("b", "Play"), ("a", "Play")]);
        });
    }

    // The player has waited for the bus to forward its signal. Wait
    // for this connection to receive everything the bus sent before us.
    fn drain_bus(link: &Link) {
        let _: String = bus::call(&link.conn, DBUS, DBUS_PATH, DBUS, "GetId", &()).unwrap();
    }

    #[test]
    fn a_status_signal_settles_an_invalidation_but_a_new_player_must_answer() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Paused");
            let mut link = stage.link();
            assert_eq!(stage.answered(1), ["a"]);
            a.announces("Playing");
            a.plays("Playing");
            let b = stage.player("b", "Paused");
            b.plays("Paused");
            drain_bus(&link);
            link.hear(Vec::new(), Vec::new());
            assert_eq!(stage.questions.try_iter().collect::<Vec<_>>(), ["a", "b"]);
            assert_eq!(link.playback(), Status::Playing);
        });
    }

    #[test]
    fn a_timeout_lasts_through_later_refreshes_for_the_same_key() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let b = stage.player("b", "Paused");
            let mut link = stage.link();
            let owner = a.conn.unique_name().unwrap().to_string();
            let mut round = 0;
            let answers = link.hear_with(Vec::new(), link.owners.values().cloned().collect(), |link, players| {
                round += 1;
                let mut replies = link.ask(players);
                if round == 1 {
                    replies.iter_mut().find(|(p, _)| p == &owner).unwrap().1 = Answer::Silent;
                    b.announces("Paused");
                } else if round == 2 {
                    a.announces("Playing");
                }
                drain_bus(link);
                replies
            });
            assert_eq!(round, 2, "only b needed a second Get");
            assert!(!answers.contains_key(&owner));
            assert_eq!(link.playback(), Status::Paused);
        });
    }

    #[test]
    fn an_invalidated_answer_at_the_retry_limit_cannot_take_a_key() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let b = stage.player("b", "Paused");
            let mut link = stage.link();
            let answers = link.hear_with(Vec::new(), link.owners.values().cloned().collect(), |link, players| {
                let replies = link.ask(players);
                a.announces("Playing");
                drain_bus(link);
                replies
            });
            assert_eq!(answers, HashMap::from([(b.conn.unique_name().unwrap().to_string(), Status::Paused)]));
            assert_eq!(link.playback(), Status::Paused);
        });
    }

    #[test]
    fn simultaneous_timeouts_bound_the_retry_list_and_pause_playback() {
        on_a_bus(|stage| {
            let mut link = stage.link();
            for i in 0..65 {
                let owner = format!(":1.{i}");
                link.says(&owner, Status::Playing);
                link.owners.insert(format!("{PREFIX}player{i}"), owner);
            }
            let answers = link.hear_with(Vec::new(), link.owners.values().cloned().collect(), |_, players| players.iter().cloned().map(|p| (p, Answer::Silent)).collect());
            assert!(answers.is_empty());
            assert_eq!(link.silent.len(), 64);
            assert_eq!(link.playback(), Status::Stopped);
        });
    }

    /// What players do while another is slow to answer counts after the
    /// answers they gave before it, and a player that joins meanwhile
    /// counts too. Before, the older answers counted last, and the one that
    /// had joined was forgotten.
    #[test]
    fn what_players_do_during_a_slow_answer_counts_after_their_own() {
        on_a_bus(|stage| {
            let (a, b, slow) = (stage.player("a", "Playing"), stage.player("b", "Paused"), stage.player("slow", "Stopped"));
            let held = slow.state.lock().unwrap();
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"]);
            a.plays("Paused");
            b.plays("Playing");
            b.plays("Paused");
            let c = stage.player("c", "Paused");
            c.plays("Playing");
            c.plays("Paused");
            drop(held);
            assert_eq!(stage.press(&remote, Command::PlayPause), ("c", "PlayPause"), "the one that joined and played last");
            c.leaves("c");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the one that played last before it");
        });
    }

    /// A player that says only that its status changed is asked for it at
    /// once, so its place among the others is right at the next key.
    #[test]
    fn a_change_announced_without_its_value_counts() {
        on_a_bus(|stage| {
            let (a, b) = (stage.player("a", "Paused"), stage.player("b", "Paused"));
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"]);
            for status in ["Playing", "Paused"] {
                b.announces(status);
                assert_eq!(stage.answered(1), ["b"]);
            }
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"));
            assert_eq!(stage.answered(2), ["a", "b"]);
            for status in ["Playing", "Paused"] {
                a.announces(status);
                assert_eq!(stage.answered(1), ["a"]);
            }
            assert_eq!(stage.press(&remote, Command::PlayPause), ("a", "PlayPause"));
        });
    }

    /// What BlueZ hears of the player registered with it.
    #[derive(Debug, PartialEq)]
    enum Heard {
        /// With an adapter: its status, and whether it says BlueZ may send
        /// it play, pause, next and previous.
        Registered {
            adapter: String,
            status: String,
            controls: bool,
        },
        Says(String),
        /// It has left the bus.
        Gone,
    }

    /// A stand-in for BlueZ: adapters with `Media1`, and what the player
    /// registered with them says, told in the order it came.
    struct Bluez {
        conn: Connection,
        adapters: Arc<Mutex<Vec<&'static str>>>,
        /// Those registered, the last one last.
        players: Arc<Mutex<Vec<String>>>,
        heard: mpsc::Receiver<Heard>,
        /// What it was asked that would have started a BlueZ that was
        /// stopped.
        starting: Arc<Mutex<Vec<String>>>,
        /// The method whose next call it holds the answer of, and the call
        /// held.
        holds: Arc<Mutex<Option<&'static str>>>,
        held: Arc<Mutex<Option<zbus::Message>>>,
    }

    type Objects = HashMap<zvariant::OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

    impl Bluez {
        fn start(address: &str, adapter: &'static str) -> Bluez {
            let conn = zbus::blocking::connection::Builder::address(address).unwrap().build().unwrap();
            let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
            let changed = format!("type='signal',path='{}',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'", headphones::PATH);
            for rule in [changed.as_str(), "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged'"] {
                dbus.add_match_rule(rule.try_into().unwrap()).unwrap();
            }
            let (adapters, players, (tell, heard)) = (Arc::new(Mutex::new(vec![adapter])), Arc::new(Mutex::new(Vec::<String>::new())), mpsc::channel());
            let (starting, holds, held) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)));
            let (c, known, registered) = (conn.clone(), adapters.clone(), players.clone());
            let (starts, holding, hold) = (starting.clone(), holds.clone(), held.clone());
            let messages = zbus::blocking::MessageIterator::from(&conn);
            std::thread::spawn(move || {
                for msg in messages.flatten() {
                    let header = msg.header();
                    let (member, sender) = (header.member().map(|m| m.to_string()).unwrap_or_default(), header.sender().map(|s| s.to_string()).unwrap_or_default());
                    if ["GetManagedObjects", "RegisterPlayer"].contains(&member.as_str()) && !header.primary().flags().contains(zbus::message::Flags::NoAutoStart) {
                        starts.lock().unwrap().push(member.clone());
                    }
                    let held = holding.lock().unwrap().take_if(|m| *m == member).is_some();
                    if held {
                        *hold.lock().unwrap() = Some(msg.clone());
                    }
                    let heard = match (msg.message_type(), member.as_str()) {
                        (zbus::message::Type::MethodCall, "GetManagedObjects") if held => None,
                        (zbus::message::Type::MethodCall, "GetManagedObjects") => {
                            let objects: Objects =
                                known.lock().unwrap().iter().map(|a| (zvariant::ObjectPath::try_from(*a).unwrap().into(), HashMap::from([("org.bluez.Media1".to_owned(), HashMap::new())]))).collect();
                            let _ = c.reply(&header, &objects);
                            None
                        }
                        (zbus::message::Type::MethodCall, "RegisterPlayer") => {
                            let (_, properties) = msg.body().deserialize::<(zvariant::OwnedObjectPath, HashMap<String, OwnedValue>)>().unwrap();
                            let said = |p: &str| properties.get(p).cloned();
                            let controls = ["CanControl", "CanPlay", "CanPause", "CanGoNext", "CanGoPrevious"].iter().all(|p| said(p).and_then(|v| bool::try_from(v).ok()) == Some(true));
                            registered.lock().unwrap().push(sender);
                            if !held {
                                let _ = c.reply(&header, &());
                            }
                            let status = said("PlaybackStatus").and_then(|v| String::try_from(v).ok()).unwrap_or_default();
                            Some(Heard::Registered { adapter: header.path().unwrap().to_string(), status, controls })
                        }
                        (zbus::message::Type::Signal, "PropertiesChanged") => {
                            let (_, changed, _) = msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>().unwrap();
                            changed.get("PlaybackStatus").cloned().map(|v| Heard::Says(String::try_from(v).unwrap()))
                        }
                        (zbus::message::Type::Signal, "NameOwnerChanged") => {
                            let (name, _, owner) = msg.body().deserialize::<(String, String, String)>().unwrap();
                            (owner.is_empty() && registered.lock().unwrap().contains(&name)).then_some(Heard::Gone)
                        }
                        _ => None,
                    };
                    if let Some(heard) = heard {
                        let _ = tell.send(heard);
                    }
                }
            });
            conn.request_name("org.bluez").unwrap();
            Bluez { conn, adapters, players, heard, starting, holds, held }
        }

        fn heard(&self) -> Heard {
            self.heard.recv().unwrap()
        }

        /// The next registration's adapter, status and controls.
        fn registered(&self) -> (String, String, bool) {
            match self.heard() {
                Heard::Registered { adapter, status, controls } => (adapter, status, controls),
                other => panic!("expected a registration, heard {other:?}"),
            }
        }

        /// What it hears until the player says `status`, at registration or
        /// after.
        fn until(&self, status: &str) {
            loop {
                match self.heard() {
                    Heard::Registered { status: said, .. } | Heard::Says(said) if said == status => return,
                    Heard::Gone => panic!("the player left before it said {status}"),
                    _ => {}
                }
            }
        }

        /// The headphones taken off (`Pause`) or put back on (`Play`), or a
        /// button on them.
        fn sends(&self, method: &str) {
            let player = self.players.lock().unwrap().last().cloned().expect("a player registered");
            self.sends_to(&player, method);
        }

        fn sends_to(&self, player: &str, method: &str) {
            self.conn.call_method(Some(player), headphones::PATH, Some(PLAYER), method, &()).unwrap();
        }

        /// It gives the answer it held, to a registration.
        fn answers(&self) {
            let held = self.held.lock().unwrap().take().expect("a registration held");
            self.conn.reply(&held.header(), &()).unwrap();
        }

        fn adds(&self, adapter: &'static str) {
            self.adapters.lock().unwrap().push(adapter);
            let interfaces: HashMap<&str, HashMap<&str, zvariant::Value<'_>>> = HashMap::from([("org.bluez.Media1", HashMap::new())]);
            self.conn.emit_signal(None::<&str>, "/", "org.freedesktop.DBus.ObjectManager", "InterfacesAdded", &(zvariant::ObjectPath::try_from(adapter).unwrap(), interfaces)).unwrap();
        }

        /// Gone as when bluetoothd stops (Olo Doctor restarts it).
        fn stops(&self) {
            self.conn.release_name("org.bluez").unwrap();
        }
    }

    /// Headphones with a wear sensor pause what they are told plays when
    /// taken off, and play it again when put back on. Before, nothing
    /// told them, and taking them off did nothing (a Bowers & Wilkins
    /// Px8, 2026-12-26). The player stays registered when BlueZ starts
    /// again or an adapter comes, says Stopped when the one playing leaves
    /// the bus, and leaves BlueZ when turned off. BlueZ tells headphones
    /// connected already of a change and not of the status a player is
    /// registered with, so each time it is registered as stopped and what
    /// plays comes after. A player already playing as it takes its name
    /// says nothing of it (Firefox), and is asked.
    #[test]
    fn headphones_pause_what_plays_and_play_it_again() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let mut remote = stage.remote(HANG_GUARD);
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            remote.headphones(true);
            assert_eq!(bluez.registered(), ("/org/bluez/hci0".into(), "Stopped".into(), true), "registered, with its controls");
            assert_eq!(bluez.heard(), Heard::Says("Playing".into()));

            bluez.sends("Pause");
            assert_eq!(stage.heard.recv().unwrap(), ("a", "Pause"), "taken off, the player playing pauses");
            a.plays("Paused");
            assert_eq!(bluez.heard(), Heard::Says("Paused".into()));
            bluez.sends("Play");
            assert_eq!(stage.heard.recv().unwrap(), ("a", "Play"), "put back on, it plays again");
            a.plays("Playing");
            assert_eq!(bluez.heard(), Heard::Says("Playing".into()));
            for button in ["Stop", "Next", "Previous"] {
                bluez.sends(button);
                assert_eq!(stage.heard.recv().unwrap(), ("a", button));
            }

            bluez.stops();
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            assert_eq!(bluez.registered(), ("/org/bluez/hci0".into(), "Stopped".into(), true), "BlueZ started again");
            assert_eq!(bluez.heard(), Heard::Says("Playing".into()));
            bluez.adds("/org/bluez/hci1");
            assert_eq!(bluez.registered(), ("/org/bluez/hci1".into(), "Stopped".into(), true), "an adapter that came");
            assert_eq!(bluez.heard(), Heard::Says("Playing".into()));

            a.leaves("a");
            assert_eq!(bluez.heard(), Heard::Says("Stopped".into()), "the player playing has left");
            let _b = stage.player("b", "Playing");
            assert_eq!(bluez.heard(), Heard::Says("Playing".into()), "one that came playing, and said nothing");
            remote.headphones(false);
            assert_eq!(bluez.heard(), Heard::Gone, "turned off");
            assert!(bluez.starting.lock().unwrap().is_empty(), "a BlueZ that was stopped would be started: {:?}", bluez.starting);
        });
    }

    /// A player with two names on the bus that gives one up still plays.
    /// Headphones were told that it had stopped, and did nothing when
    /// taken off.
    #[test]
    fn a_player_that_gives_up_one_of_two_names_still_counts() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            a.takes("another");
            let b = stage.player("b", "Stopped");
            let mut remote = stage.remote(HANG_GUARD);
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            remote.headphones(true);
            bluez.until("Playing");
            assert_eq!(stage.answered(2), ["a", "b"]);

            a.leaves("a");
            // (Its answers say that the thread has heard of the name. A key
            // would look at the bus again.)
            for _ in 0..2 {
                b.announces("Stopped");
                assert_eq!(stage.answered(1), ["b"]);
            }
            a.plays("Paused");
            assert_eq!(bluez.heard(), Heard::Says("Paused".into()), "nothing said before it paused");
            a.leaves("another");
            assert_eq!(bluez.heard(), Heard::Says("Stopped".into()), "its last name given up");
        });
    }

    /// A player that has given up its name is no player, though its program
    /// is still on the bus: neither the answer it was slow to give nor what
    /// it says after counts. It came back as playing until the next key, and
    /// headphones put back on started another player.
    #[test]
    fn a_player_that_gave_up_its_name_counts_no_more() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let b = stage.player("b", "Paused");
            let mut remote = stage.remote(HANG_GUARD);
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            remote.headphones(true);
            bluez.until("Playing");
            assert_eq!(stage.answered(2), ["a", "b"]);
            stage.questions.try_iter().count();

            let slow = a.state.lock().unwrap();
            a.changed(&HashMap::new(), &["PlaybackStatus"]);
            assert_eq!(stage.questions.recv().unwrap(), "a", "asked, and it hasn't answered");
            a.leaves("a");
            drop(slow);
            assert_eq!(bluez.heard(), Heard::Says("Paused".into()), "what the player that is left says");
            a.plays("Playing");
            b.plays("Stopped");
            assert_eq!(bluez.heard(), Heard::Says("Stopped".into()), "nothing said of the one with no name");
        });
    }

    #[test]
    fn airpods_stop_controlling_a_player_when_it_releases_its_last_name() {
        on_a_bus(|stage| {
            let c = zbus::blocking::connection::Builder::address(stage.address.as_str()).unwrap().method_timeout(HANG_GUARD).build().unwrap();
            let music = stage.player("music", "Playing");
            let player = playing_on(&c).unwrap().pop().unwrap();
            music.takes("album");
            player.pause().unwrap();
            music.plays("Paused");
            music.leaves("music");
            let _replacement = stage.player_as("new", "music", "Paused");
            // The original player still owns the album name.
            player.play().unwrap();
            music.plays("Playing");
            player.pause().unwrap();
            music.plays("Paused");

            // Both apps still answer bus calls. Neither is a player
            // we should resume after the original gives up its last name.
            music.leaves("album");
            let _ = player.play();
            music.plays("Playing");
            let _ = player.pause();
            assert_eq!(stage.heard.try_iter().collect::<Vec<_>>(), [("music", "Pause"), ("music", "Play"), ("music", "Pause")]);
        });
    }

    #[test]
    fn airpods_leave_manual_playback_changes_alone() {
        on_a_bus(|stage| {
            let music = stage.player("music", "Playing");
            let conn = zbus::blocking::connection::Builder::address(stage.address.as_str()).unwrap().method_timeout(HANG_GUARD).build().unwrap();
            let current = || playing_on(&conn).unwrap().pop().unwrap();

            // The player can pause on its own while another one's reply
            // is pending. It must not join the list to resume.
            let delayed = current();
            music.plays("Paused");
            if delayed.pause().is_ok() {
                delayed.play().unwrap();
            }

            // After our Pause, a manual Play or Stop supersedes the
            // pending resume. A player left paused should resume once.
            for status in ["Playing", "Stopped", "Paused"] {
                music.plays("Playing");
                let player = current();
                player.pause().unwrap();
                music.plays("Paused");
                music.plays(status);
                player.play().unwrap();
            }
            assert_eq!(stage.heard.try_iter().collect::<Vec<_>>(), [("music", "Pause"), ("music", "Pause"), ("music", "Pause"), ("music", "Play")]);
        });
    }

    /// A player's name can change hands while a key waits for the answers.
    /// The key is for the program that has the name now, whether it plays
    /// already or starts and says so. It went to the one that had given the
    /// name up, or to another.
    #[test]
    fn putting_a_bud_back_does_not_play_a_restarted_player() {
        let connect = |stage: &Stage| zbus::blocking::connection::Builder::address(stage.address.as_str()).unwrap().method_timeout(HANG_GUARD).build().unwrap();
        let (saved, paused) = mpsc::channel();
        on_a_bus(move |stage| {
            let c = connect(stage);
            let name = format!("{PREFIX}radio");
            let original = stage.player_as("old", "radio", "Playing");
            original.takes("second_name");
            let old_owner = original.conn.unique_name().unwrap().to_string();
            let mut active = playing_on(&c).unwrap();
            assert_eq!(active.len(), 1);
            let player = active.pop().unwrap();
            player.pause().unwrap();
            assert_eq!(stage.heard.recv_timeout(HANG_GUARD).unwrap(), ("old", "Pause"));
            original.plays("Paused");
            player.play().unwrap();
            assert_eq!(stage.heard.recv_timeout(HANG_GUARD).unwrap(), ("old", "Play"));
            original.plays("Playing");
            player.pause().unwrap();
            assert_eq!(stage.heard.recv_timeout(HANG_GUARD).unwrap(), ("old", "Pause"));

            // Wait for the old connection to close before its name is reused.
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(DBUS)
                .unwrap()
                .interface(DBUS)
                .unwrap()
                .member("NameOwnerChanged")
                .unwrap()
                .arg(0, name.as_str())
                .unwrap()
                .arg(2, "")
                .unwrap()
                .build();
            let mut ended = zbus::blocking::MessageIterator::for_match_rule(rule, &c, Some(8)).unwrap();
            original.conn.close().unwrap();
            let goodbye = ended.next().unwrap().unwrap();
            assert_eq!(goodbye.body().deserialize::<(String, String, String)>().unwrap(), (name, old_owner.clone(), String::new()));
            drop(ended);

            let replacement = stage.player_as("new", "radio", "Stopped");
            assert_ne!(old_owner, replacement.conn.unique_name().unwrap().as_str());
            // The stand-in reports every command before it replies.
            assert!(player.play().is_err());
            assert_eq!(stage.heard.try_recv().ok(), None);
            c.close().unwrap();
            saved.send((player, old_owner)).unwrap();
        });

        // A new bus assigns the same connection numbers from the beginning.
        let (player, old_owner) = paused.recv_timeout(HANG_GUARD).unwrap();
        on_a_bus(move |stage| {
            let _c = connect(stage);
            let other = stage.player("radio", "Stopped");
            assert_eq!(old_owner, other.conn.unique_name().unwrap().as_str());
            assert!(player.play().is_err());
            assert_eq!(stage.heard.try_recv().ok(), None);
        });
    }

    #[test]
    fn a_key_goes_to_the_player_that_took_the_name() {
        for starts in [false, true] {
            on_a_bus(move |stage| {
                let old = stage.player_as("old", "a", "Playing");
                let _b = stage.player("b", "Paused");
                let remote = stage.remote(HANG_GUARD);
                assert_eq!(stage.answered(2), ["b", "old"]);

                let slow = old.state.lock().unwrap();
                remote.send(Command::Next);
                assert_eq!(stage.answered(1), ["b"], "the key's question");
                old.leaves("a");
                let new = stage.player_as("new", "a", if starts { "Stopped" } else { "Playing" });
                if starts {
                    new.plays("Playing");
                }
                drop(slow);
                assert_eq!(stage.heard.recv().unwrap(), ("new", "Next"), "it said so itself: {starts}");
            });
        }
    }

    /// A player says that it plays, and then the object that plays is gone
    /// and it answers with an error. The error came last, so it counts, for
    /// the key and for the headphones. They were told that it played on.
    #[test]
    fn a_player_that_fails_after_it_said_it_plays_counts_no_more() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Stopped");
            let b = stage.player("b", "Paused");
            let mut remote = stage.remote(HANG_GUARD);
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            remote.headphones(true);
            bluez.until("Paused");
            assert_eq!(stage.answered(2), ["a", "b"]);

            let mut slow = a.state.lock().unwrap();
            remote.send(Command::Next);
            assert_eq!(stage.answered(1), ["b"], "the key's question");
            a.changed(&HashMap::from([("PlaybackStatus", zvariant::Value::from("Playing"))]), &[]);
            slow.1 = Does::Fails;
            drop(slow);
            assert_eq!(stage.heard.recv().unwrap(), ("b", "Next"));
            b.plays("Stopped");
            assert_eq!(bluez.heard(), Heard::Says("Stopped".into()), "nothing said of the one that failed");
        });
    }

    /// Turned off, or in a session left in the background, headphones reach
    /// no player from that moment, though BlueZ hasn't answered the
    /// registration yet. The thread waited for that answer first, and
    /// meanwhile headphones paused the music of a session nobody was
    /// looking at. Turned on again, only the new thread's player counts.
    #[test]
    fn headphones_turned_off_while_being_registered_reach_no_player() {
        on_a_bus(|stage| {
            let _a = stage.player("a", "Playing");
            let mut remote = stage.remote(HANG_GUARD);
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            *bluez.holds.lock().unwrap() = Some("RegisterPlayer");
            remote.headphones(true);
            bluez.registered();
            let off = bluez.players.lock().unwrap()[0].clone();
            remote.headphones(false);
            bluez.sends_to(&off, "Pause");
            assert_eq!(stage.press(&remote, Command::Next), ("a", "Next"), "only the key");

            remote.headphones(true);
            bluez.registered();
            assert_eq!(bluez.heard(), Heard::Says("Playing".into()));
            bluez.sends_to(&off, "Pause");
            bluez.sends("Stop");
            assert_eq!(stage.heard.recv().unwrap(), ("a", "Stop"), "only the new one's");
            bluez.answers();
            assert_eq!(bluez.heard(), Heard::Gone, "the old one leaves, and says nothing first");
            bluez.sends("Play");
            assert_eq!(stage.heard.recv().unwrap(), ("a", "Play"), "the new one is still there");
        });
    }

    /// The system bus couldn't be reached once (or has gone since). The next
    /// change of the settings, or the session coming back to the front,
    /// tries again. Before, headphones did nothing until the setting was
    /// turned off and on. A BlueZ that hangs when asked for its adapters
    /// holds the thread no longer than the connection's time for a call, so
    /// an adapter that comes after is registered.
    #[test]
    fn headphones_are_tried_again_after_a_failure() {
        on_a_bus(|stage| {
            let address = stage.address.clone();
            let connect = move |answer| zbus::blocking::connection::Builder::address(address.as_str())?.method_timeout(answer).build();
            let (players, failed) = (connect.clone(), AtomicBool::new(false));
            // (The one wait of the test is for the answer that never comes.)
            let bluez = move || if failed.swap(true, Ordering::SeqCst) { connect(Duration::from_millis(100)) } else { Err(zbus::Error::Failure("no system bus".into())) };
            let mut remote = Remote::on(Arc::new(move || players(HANG_GUARD)), Arc::new(bluez)).unwrap();
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            *bluez.holds.lock().unwrap() = Some("GetManagedObjects");
            // (The guard outside can't stop this thread.)
            let guard = Instant::now() + HANG_GUARD;
            while bluez.held.lock().unwrap().is_none() {
                assert!(Instant::now() < guard, "not tried again");
                remote.headphones(true);
                std::thread::yield_now();
            }
            bluez.adds("/org/bluez/hci1");
            assert_eq!(bluez.registered().0, "/org/bluez/hci1");
        });
    }
}
