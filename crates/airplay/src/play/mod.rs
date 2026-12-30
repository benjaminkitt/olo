//! Playing a film on a receiver by its address (how a play goes is said
//! the same way for AirPlay's, here, and a Chromecast's,
//! [`crate::cast`]): the receiver is told
//! where the film is, fetches it and plays it itself, so the picture
//! and the sound are the file's own, untouched ([`Play::begin`]). A file
//! on this computer is served to it for the length of the play
//! (`serve`); something on the web is played from where it is.
//!
//! How a play is asked for is AirPlay 2's, which isn't published: this
//! follows what pyatv, which plays to Apple TVs, has found, in both the
//! ways it has known. *The newer* (what tvOS 26 and 27 take): after the
//! session is set up (SETUP, the event channel, RECORD) a stream for
//! commands is set up and the film is put in the receiver's queue by a
//! command, started by another, and the receiver says how its player is
//! doing on the event channel. *The older* (`POST /play`, then asking
//! `/playback-info` every second) is fallen back to when a receiver
//! doesn't take the newer.
//!
//! The session is kept alive by a word every two seconds (`/feedback`),
//! as Apple's senders do; it ends when the film does, when the receiver
//! goes on to something else, or when the [`Play`] is dropped.

pub(crate) mod events;
#[doc(hidden)]
pub mod fake;
pub(crate) mod lists;
pub(crate) mod media;
pub(crate) mod rtsp;
pub(crate) mod serve;
pub(crate) mod timing;

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ::plist::Value;

pub use self::media::{Kind, cast_kind_of, kind_of};
use self::{
    events::{Event, Events},
    lists as pl,
    rtsp::{BPLIST, Rtsp},
    serve::Served,
    timing::Timing,
};
use crate::pairing::{self, Answer, Cipher, Closer, Credentials, Http, hap::random, verify};

const EVENTS_SALT: &str = "Events-Salt";
/// What this sender says it is, where a receiver may mind: as pyatv
/// says, which receivers are known to take.
const AGENT: &str = "AirPlay/550.10";
const COMMAND_AGENT: &str = "AirPlay/870.14.1";
/// The kind of client a stream of commands is for.
const REMOTE_CONTROL: &str = "A6B27562-B43A-4F2D-B75F-82391E250194";

/// What is to be played.
#[derive(Debug, Clone, PartialEq)]
pub enum What {
    /// A file on this computer: served to the receiver while it plays.
    File(PathBuf),
    /// Something on the web (http or https), which the receiver fetches
    /// from there.
    Address(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The receiver couldn't be reached, isn't the one paired with, or
    /// doesn't know us ([`pairing::Error`]).
    Receiver(pairing::Error),
    /// The file can't be read.
    File(String),
    /// Not something a receiver plays by itself: why.
    CantPlay(&'static str),
    /// Not an address a receiver can fetch.
    Address(String),
    /// The receiver refused a step of the play: which, and its status.
    Refused(&'static str, u16),
    /// It answered a step with something that isn't that step's answer.
    Unexpected(&'static str),
    /// A Chromecast's.
    Cast(crate::cast::Error),
}

impl From<crate::cast::Error> for Error {
    fn from(e: crate::cast::Error) -> Error {
        Error::Cast(e)
    }
}

impl From<pairing::Error> for Error {
    fn from(e: pairing::Error) -> Error {
        Error::Receiver(e)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Receiver(e) => write!(f, "{e}"),
            Error::File(e) => write!(f, "{e}"),
            Error::CantPlay(why) => write!(f, "{why}"),
            Error::Address(a) => write!(f, "{a} isn't an address a receiver can fetch (http:// or https://)"),
            Error::Refused(step, 403) => write!(f, "the receiver refused {step} (403: it doesn't take it from this sender)"),
            Error::Refused(step, status) => write!(f, "the receiver refused {step} ({status})"),
            Error::Unexpected(what) => write!(f, "the receiver answered with something unexpected ({what})"),
            Error::Cast(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

/// Why an older AirPlay receiver didn't confirm a request to stop.
#[derive(Debug, Clone, PartialEq)]
pub enum StopError {
    Refused(u16),
    Unconfirmed(Option<pairing::Error>),
}

impl std::fmt::Display for StopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(status) => Error::Refused("to stop", *status).fmt(f),
            Self::Unconfirmed(Some(e)) => write!(f, "the receiver didn't confirm the stop ({e})"),
            Self::Unconfirmed(None) => f.write_str("the receiver didn't confirm the stop"),
        }
    }
}

impl std::error::Error for StopError {}

/// Told each thing said to the receiver and by it.
pub type Trace = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct Options {
    /// Where in the film to begin, in seconds.
    pub from: f64,
    /// What the receiver is to know this sender as.
    pub name: String,
    /// How long the receiver is waited on for each answer.
    pub wait: Duration,
    /// How often it is told the session is alive (Apple's senders: 2 s).
    pub feedback: Duration,
    /// How long it has to begin playing before it's given up on.
    pub start: Duration,
    /// For finding out why a receiver won't play: each step and what it
    /// said to it, and each thing it says by itself.
    pub trace: Option<Trace>,
}

impl Default for Options {
    fn default() -> Options {
        Options { from: 0.0, name: "Olo".into(), wait: Duration::from_secs(8), feedback: Duration::from_secs(2), start: Duration::from_secs(30), trace: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Asked for; the receiver is fetching it (or fetching more).
    Loading,
    Playing,
    Paused,
    /// It played to its end.
    Ended,
    /// The receiver left it: stopped there, or gone on to something
    /// else, or gone.
    Left,
    /// It never played: [`Now::why`].
    Failed,
}

impl State {
    /// Nothing more comes of this play.
    pub fn over(self) -> bool {
        matches!(self, State::Ended | State::Left | State::Failed)
    }
}

/// How a play is doing.
#[derive(Debug, Clone)]
pub struct Now {
    pub state: State,
    /// Where in the film it was when this was learnt, in seconds
    /// ([`Now::position_now`] is where it is by now).
    pub position: Option<f64>,
    pub duration: Option<f64>,
    /// How fast it plays (1: as filmed; 0: not).
    pub rate: f64,
    /// Why, where the state wants saying why.
    pub why: Option<String>,
    pub(crate) learnt: Instant,
}

impl PartialEq for Now {
    fn eq(&self, other: &Now) -> bool {
        (self.state, self.position, self.duration, self.rate, &self.why) == (other.state, other.position, other.duration, other.rate, &other.why)
    }
}

impl Now {
    /// Asked for, to begin at `from` (which is where it is until the
    /// receiver says otherwise).
    fn loading(from: f64) -> Now {
        Now { state: State::Loading, position: (from > 0.0).then_some(from), duration: None, rate: 0.0, why: None, learnt: Instant::now() }
    }

    /// Where in the film it is by now: a receiver says where it is when
    /// it starts and when that changes, not as it goes.
    pub fn position_now(&self) -> Option<f64> {
        let at = self.position?;
        let at = if self.state == State::Playing { at + self.learnt.elapsed().as_secs_f64() * self.rate } else { at };
        Some(self.duration.map_or(at, |d| at.min(d)))
    }
}

pub(crate) struct Shared {
    now: Mutex<Now>,
    changed: Condvar,
    /// Asked to stop: no more is said to the receiver but goodbye.
    stop: AtomicBool,
    /// It has played, so its stopping is the film's end and not its
    /// beginning.
    pub(crate) started: AtomicBool,
    trace: Option<Trace>,
}

impl Shared {
    pub(crate) fn new(options: &Options) -> Arc<Shared> {
        Arc::new(Shared { now: Mutex::new(Now::loading(options.from)), changed: Condvar::new(), stop: AtomicBool::new(false), started: AtomicBool::new(false), trace: options.trace.clone() })
    }

    pub(crate) fn say(&self, text: impl FnOnce() -> String) {
        if let Some(trace) = &self.trace {
            trace(&text());
        }
    }

    /// How it's doing, changed (when it was learnt, too).
    pub(crate) fn set(&self, change: impl FnOnce(&mut Now)) {
        let mut now = self.now.lock().unwrap();
        if now.state.over() || self.stopping() {
            return;
        }
        let before = now.clone();
        change(&mut now);
        if *now != before {
            self.changed.notify_all();
        }
    }

    pub(crate) fn over(&self, state: State, why: Option<String>) {
        self.set(|now| {
            (now.position, now.learnt) = (now.position_now(), Instant::now());
            (now.state, now.rate, now.why) = (state, 0.0, why);
        });
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stop.load(Relaxed)
    }

    fn interrupt(&self) {
        let _now = self.now.lock().unwrap();
        self.stop.store(true, Relaxed);
        self.changed.notify_all();
    }

    pub(crate) fn state(&self) -> State {
        self.now.lock().unwrap().state
    }

    pub(crate) fn now(&self) -> Now {
        self.now.lock().unwrap().clone()
    }

    /// Where it is, how long it is and how fast it goes, as a receiver
    /// that's asked has said.
    pub(crate) fn learnt(&self, position: f64, duration: f64, rate: f64) {
        self.set(|now| {
            (now.position, now.duration, now.rate, now.learnt) = (Some(position), Some(duration), rate, Instant::now());
            now.state = if rate > 0.0 { State::Playing } else { State::Paused };
        });
    }

    /// Asleep for `tick`: false once it's over or stopped, at once.
    pub(crate) fn sleeps(&self, tick: Duration) -> bool {
        let wake = Instant::now() + tick;
        let mut now = self.now.lock().unwrap();
        loop {
            if self.stopping() || now.state.over() {
                return false;
            }
            let left = wake.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            now = self.changed.wait_timeout(now, left).unwrap().0;
        }
    }

    /// Until it's over, stopped, or `started`: false if `wait` went by
    /// with none of them.
    pub(crate) fn begins(&self, wait: Duration) -> bool {
        let now = self.now.lock().unwrap();
        let waiting = |now: &mut Now| !(self.stopping() || now.state.over() || self.started.load(Relaxed));
        !self.changed.wait_timeout_while(now, wait, waiting).unwrap().1.timed_out()
    }
}

/// The control connection and what is said on it, by whichever way the
/// receiver took.
pub(crate) struct Control {
    shared: Arc<Shared>,
    rtsp: Rtsp,
    session: String,
    /// The newer way's stream of commands; None: the older way.
    stream: Option<String>,
}

impl Control {
    fn step(&mut self, method: &str, uri: Option<&str>, body: Option<&Value>) -> Result<Answer, pairing::Error> {
        self.rtsp.send(method, uri, "RTSP/1.0", AGENT, &[], body)
    }

    /// A command to the receiver's player (the newer way).
    fn command(&mut self, command: &Value) -> Result<Answer, pairing::Error> {
        let body = pl::dict([("params", pl::dict([("data", Value::Data(pl::write(command)))]))]);
        let stream = self.stream.as_deref().unwrap_or("1");
        self.rtsp.send("POST", Some("/command"), "HTTP/1.1", COMMAND_AGENT, &[("X-Apple-ProtocolVersion", "1"), ("X-Apple-Session-ID", &self.session), ("X-Apple-StreamID", stream)], Some(&body))
    }

    fn rate(&mut self, rate: f64) -> Result<Answer, pairing::Error> {
        match self.stream {
            Some(_) => self.command(&pl::dict([("type", Value::from("setRate")), ("rate", Value::from(rate))])),
            None => self.step("POST", Some(&format!("/rate?value={rate:.6}")), None),
        }
    }
}

/// What a play is paused by, whichever way the receiver is spoken to.
pub(crate) trait Pauses: Send + Sync {
    fn pause(&self, paused: bool) -> Result<(), Error>;
}

impl Pauses for Mutex<Control> {
    fn pause(&self, paused: bool) -> Result<(), Error> {
        let mut control = self.lock().unwrap();
        // Stop may have sent TEARDOWN while we waited for the connection.
        if control.shared.stopping() {
            return Err(Error::CantPlay("the play has stopped"));
        }
        let answer = control.rate(if paused { 0.0 } else { 1.0 })?;
        if answer.status < 300 { Ok(()) } else { Err(Error::Refused(if paused { "to pause" } else { "to go on" }, answer.status)) }
    }
}

/// A film playing on a receiver. Dropped, it's stopped there.
pub struct Play {
    shared: Arc<Shared>,
    control: Arc<dyn Pauses>,
    session: Option<Box<dyn Finish>>,
    served: Option<Served>,
}

/// Cast and HomeKit close the session on drop. Older AirPlay also
/// reports whether the receiver acknowledged the stop.
pub(crate) trait Finish: Send {
    fn finish(self: Box<Self>) -> Result<(), StopError> {
        Ok(())
    }
}

/// An AirPlay play's session.
struct Session {
    shared: Arc<Shared>,
    teardown: mpsc::Receiver<Option<u16>>,
    closer: Closer,
    keep: Option<JoinHandle<()>>,
    events: Option<Events>,
    timing: Option<Timing>,
}

/// A play's controls for another thread (a signal's): it wakes whoever
/// waits in [`Play::next`], and pauses.
#[derive(Clone)]
pub struct Remote {
    shared: Arc<Shared>,
    control: Arc<dyn Pauses>,
}

impl Remote {
    /// Whoever waits in [`Play::next`] is woken, to stop the play.
    pub fn interrupt(&self) {
        self.shared.interrupt();
    }

    /// Pause it, or go on (the receiver says when it has).
    pub fn pause(&self, paused: bool) -> Result<(), Error> {
        self.control.pause(paused)
    }
}

impl Play {
    /// A play begun some other way (a Chromecast's), its session handed
    /// over.
    pub(crate) fn of(shared: Arc<Shared>, control: Arc<dyn Pauses>, session: Box<dyn Finish>, served: Option<Served>) -> Play {
        Play { shared, control, session: Some(session), served }
    }

    /// Ask the receiver at `at`, paired with (`credentials`), to play
    /// `what`. It returns when the receiver has taken the request: the
    /// film is then loading ([`Play::next`] says how it goes on). It
    /// blocks for as long as the receiver takes to answer each step:
    /// off a looper.
    pub fn begin(at: SocketAddr, credentials: &Credentials, what: &What, options: &Options) -> Result<Play, Error> {
        // What it is, before anything is said to anyone.
        let file = match what {
            What::File(path) => Some(media::open_file(path, kind_of)?),
            What::Address(a) if a.starts_with("http://") || a.starts_with("https://") => None,
            What::Address(a) => return Err(Error::Address(a.clone())),
        };
        let shared = Shared::new(options);
        let told = |step: &str, answer: &Answer| shared.say(|| format!("{step}: {}{}", answer.status, pl::read(&answer.body).map(|v| format!(" {}", brief(&v))).unwrap_or_default()));
        let refused = |step: &'static str, answer: &Answer| if answer.status < 300 { Ok(()) } else { Err(Error::Refused(step, answer.status)) };

        // The connection, each side proved to the other, enciphered.
        let mut http = Http::connect(at, options.wait)?;
        let session = verify(&mut http, credentials)?;
        http.encipher(session.control());
        shared.say(|| "connected, and each side proved".to_owned());
        let (Some(local), Some(peer)) = (http.local(), http.peer()) else { return Err(Error::Unexpected("a connection without its ends")) };
        // Timing needs a free descriptor to wake its worker on drop.
        // Reserve the closer first so a failed clone starts no worker.
        let closer = http.closer().ok_or(Error::Unexpected("a connection that cannot be interrupted"))?;
        let timing = Timing::start(local.ip()).map_err(|e| Error::Receiver(pairing::Error::Io(e.to_string())))?;
        let mut control = Control { shared: shared.clone(), rtsp: Rtsp::new(http), session: uuid(), stream: None };

        // The session.
        let sender = sender_id();
        let setup = control.step(
            "SETUP",
            None,
            Some(&pl::dict([
                ("deviceID", Value::from(sender.as_str())),
                ("sessionUUID", Value::from(control.session.as_str())),
                ("sessionCorrelationUUID", Value::from(uuid())),
                ("timingPort", Value::from(i64::from(timing.port))),
                ("timingProtocol", Value::from("NTP")),
                ("isMultiSelectAirPlay", Value::from(true)),
                ("groupContainsGroupLeader", Value::from(false)),
                ("macAddress", Value::from(sender.as_str())),
                ("model", Value::from("iPhone14,3")),
                ("name", Value::from(options.name.as_str())),
                ("osBuildVersion", Value::from("20F66")),
                ("osName", Value::from("iPhone OS")),
                ("osVersion", Value::from("16.5")),
                ("senderSupportsRelay", Value::from(false)),
                ("sourceVersion", Value::from("690.7.1")),
                ("statsCollectionEnabled", Value::from(false)),
            ])),
        )?;
        told("SETUP", &setup);
        refused("the session", &setup)?;
        let event_port = pl::read(&setup.body)
            .and_then(|v| pl::at(&v, &["eventPort"]).and_then(pl::number))
            .filter(|p| (1.0..65536.0).contains(p))
            .ok_or(Error::Unexpected("no event port in its answer to SETUP"))? as u16;

        // The event channel: its keys are named from the receiver's side
        // (what it writes, we read).
        let event_keys = || Cipher::new(&session.key(EVENTS_SALT, "Events-Read-Encryption-Key"), &session.key(EVENTS_SALT, "Events-Write-Encryption-Key"));
        let mut tries = 0;
        let events = loop {
            let hearer = shared.clone();
            match Events::connect(SocketAddr::new(peer.ip(), event_port), event_keys(), options.wait, move |event| heard(&hearer, event)) {
                Ok(events) => break events,
                // (Some receivers open the port a moment after naming it.)
                Err(_) if tries < 5 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(300));
                }
                Err(e) => return Err(Error::Receiver(pairing::Error::Io(format!("its event channel: {e}")))),
            }
        };

        // Where the film is, for the receiver.
        let (address, served) = match (file, what) {
            (Some((file, kind)), _) => {
                let served = Served::start(file, kind, local.ip(), "").map_err(|e| Error::File(format!("the film couldn't be served: {e}")))?;
                (served.url.clone(), Some(served))
            }
            (None, What::Address(a)) => (a.clone(), None),
            (None, What::File(_)) => unreachable!("a file has its kind"),
        };

        told("GET /info", &control.step("GET", Some("/info"), None)?);
        let record = control.step("RECORD", None, None)?;
        told("RECORD", &record);
        refused("the session's start", &record)?;

        // The newer way: a stream of commands, and the film put in the
        // receiver's queue.
        let streams = control.step(
            "SETUP",
            None,
            Some(&pl::dict([(
                "streams",
                Value::Array(vec![pl::dict([
                    ("clientUUID", Value::from(uuid())),
                    ("clientTypeUUID", Value::from(REMOTE_CONTROL)),
                    ("channelID", Value::from(format!("{sender}-RCS-1"))),
                    ("controlType", Value::from(1i64)),
                    ("type", Value::from(130i64)),
                ])]),
            )])),
        )?;
        told("SETUP of a stream of commands", &streams);
        control.stream = (streams.status < 300).then(|| pl::read(&streams.body)).flatten().and_then(|v| {
            let id = v.as_dictionary()?.get("streams")?.as_array()?.first()?.as_dictionary()?.get("streamID")?;
            id.as_string().map(str::to_owned).or_else(|| pl::number(id).map(|n| (n as i64).to_string()))
        });
        let item = uuid();
        if control.stream.is_some() {
            let mut film = vec![
                ("uuid", Value::from(item.as_str())),
                ("mediaType", Value::from("file")),
                ("Content-Location", Value::from(address.as_str())),
                ("Start-Position-Seconds", Value::from(options.from)),
            ];
            if options.from > 0.0 {
                // (tvOS 27 reads where to begin from this one.)
                film.push(("Start-Position", pl::time(options.from)));
            }
            let film = Value::Dictionary(film.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
            let put = control.command(&pl::dict([("type", Value::from("insertPlayQueueItem")), ("item", film)]))?;
            told("insertPlayQueueItem", &put);
            if put.status >= 300 {
                shared.say(|| "it doesn't take the film that way: the older way".to_owned());
                control.stream = None;
            }
        }
        if control.stream.is_some() {
            let about = pl::dict([("uuid", Value::from(item.as_str()))]);
            for (name, value, of) in [("isInterestedInDateRange", Value::from(true), Some(about)), ("actionAtItemEnd", Value::from(1i64), None)] {
                let mut property = vec![("type".to_owned(), Value::from("setProperty")), ("value".to_owned(), value), ("property".to_owned(), Value::from(name))];
                property.extend(of.map(|of| ("item".to_owned(), of)));
                told(name, &control.command(&Value::Dictionary(property.into_iter().collect()))?);
            }
            let rate = control.rate(1.0)?;
            told("setRate", &rate);
            refused("to start the film", &rate)?;
        } else {
            ask_the_older_way(&mut control, &address, options.from, &told)?;
        }

        let older = control.stream.is_none();
        let control = Arc::new(Mutex::new(control));
        let came = served.as_ref().map(|s| Box::new(s.came()) as Box<dyn Fn() -> bool + Send>);
        let mut session = Session::start(shared.clone(), control.clone(), closer, options.clone(), older, came)?;
        session.events = Some(events);
        session.timing = Some(timing);
        Ok(Play { shared, control, session: Some(Box::new(session)), served })
    }

    /// How it is doing.
    pub fn now(&self) -> Now {
        self.shared.now.lock().unwrap().clone()
    }

    /// How it is doing once that differs from `seen`: waits for it, for
    /// `wait` at most, or until interrupted.
    pub fn next(&self, seen: &Now, wait: Option<Duration>) -> Now {
        let deadline = wait.map(|w| Instant::now() + w);
        let mut now = self.shared.now.lock().unwrap();
        loop {
            if *now != *seen || self.shared.stopping() {
                return now.clone();
            }
            now = match deadline {
                None => self.shared.changed.wait(now).unwrap(),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return now.clone();
                    }
                    self.shared.changed.wait_timeout(now, left).unwrap().0
                }
            };
        }
    }

    pub fn remote(&self) -> Remote {
        Remote { shared: self.shared.clone(), control: self.control.clone() }
    }

    pub fn interrupted(&self) -> bool {
        self.shared.stopping()
    }

    /// Pause it, or go on (the receiver says when it has).
    pub fn pause(&self, paused: bool) -> Result<(), Error> {
        self.remote().pause(paused)
    }

    /// How many bytes of the file the receiver has fetched (None: it
    /// plays from the web).
    pub fn fetched(&self) -> Option<u64> {
        self.served.as_ref().map(Served::sent)
    }

    /// Stop the film. Only older AirPlay reports a stop error here.
    /// The last playback report describes the film itself.
    pub fn finish(mut self) -> Result<(), StopError> {
        self.end()
    }

    fn end(&mut self) -> Result<(), StopError> {
        let Some(session) = self.session.take() else { return Ok(()) };
        self.shared.interrupt();
        // Keep serving the file until the session closes.
        session.finish()
    }

    /// Stop and discard the result.
    pub fn stop(self) {}
}

impl Drop for Play {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

impl Finish for Session {}

impl Session {
    fn start(shared: Arc<Shared>, control: Arc<Mutex<Control>>, closer: Closer, options: Options, older: bool, came: Option<Box<dyn Fn() -> bool + Send>>) -> Result<Self, Error> {
        let (done, teardown) = mpsc::channel();
        let play = shared.clone();
        let keep = std::thread::Builder::new()
            .name("airplay-keep".into())
            .spawn(move || {
                keep(&play, &control, &options, older, came);
                // The film can end before its owner drops the play.
                let now = play.now.lock().unwrap();
                drop(play.changed.wait_while(now, |_| !play.stopping()).unwrap());
                let status = control.lock().unwrap().step("TEARDOWN", None, None).ok().map(|a| a.status);
                let _ = done.send(status);
            })
            .map_err(|e| Error::Receiver(pairing::Error::Io(e.to_string())))?;
        Ok(Self { shared, teardown, closer, keep: Some(keep), events: None, timing: None })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Give the worker one second for both the pending request and
        // TEARDOWN. Closing the socket wakes it if the receiver went away.
        if let Ok(Some(status)) = self.teardown.recv_timeout(Duration::from_secs(1)) {
            self.shared.say(|| format!("TEARDOWN: {status}"));
        }
        self.closer.close();
        if let Some(keep) = self.keep.take() {
            let _ = keep.join();
        }
        (self.events, self.timing) = (None, None);
    }
}

/// The older way of asking: `/play` with the address, then the
/// properties and the rate pyatv has found Apple's senders to set
/// (without the rate it stays paused).
fn ask_the_older_way(control: &mut Control, address: &str, from: f64, told: &dyn Fn(&str, &Answer)) -> Result<(), Error> {
    let body = pl::write(&pl::dict([
        ("Content-Location", Value::from(address)),
        ("Start-Position-Seconds", Value::from(from)),
        ("uuid", Value::from(uuid().to_lowercase())),
        ("streamType", Value::from(1i64)),
        ("mediaType", Value::from("file")),
        ("mightSupportStorePastisKeyRequests", Value::from(true)),
        ("playbackRestrictions", Value::from(0i64)),
        ("secureConnectionMs", Value::from(22i64)),
        ("volume", Value::from(1.0)),
        ("infoMs", Value::from(122i64)),
        ("connectMs", Value::from(18i64)),
        ("authMs", Value::from(0i64)),
        ("bonjourMs", Value::from(0i64)),
        ("referenceRestrictions", Value::from(3i64)),
        ("SenderMACAddress", Value::from(sender_id())),
        ("model", Value::from("iPhone14,3")),
        ("postAuthMs", Value::from(0i64)),
        ("clientBundleID", Value::from("org.olo.airplay")),
        ("clientProcName", Value::from("org.olo.airplay")),
        ("osBuildVersion", Value::from("20G1116")),
        ("rate", Value::from(1.0)),
    ]));
    let (length, session) = (body.len().to_string(), uuid().to_lowercase());
    let head =
        [("User-Agent", AGENT), ("Content-Length", length.as_str()), ("Content-Type", BPLIST), ("X-Apple-ProtocolVersion", "1"), ("X-Apple-Session-ID", session.as_str()), ("X-Apple-Stream-ID", "1")];
    let mut tries = 0;
    loop {
        let answer = control.rtsp.http.exchange("POST /play HTTP/1.1", &head, &body)?;
        told("POST /play", &answer);
        match answer.status {
            // (A receiver sometimes answers 500 and then takes it.)
            500 if tries < 2 => {
                tries += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
            status if status >= 400 => return Err(Error::Refused("to play it", status)),
            _ => break,
        }
    }
    let never = pl::dict([("value", pl::dict([("flags", Value::from(0i64)), ("value", Value::from(0i64)), ("epoch", Value::from(0i64)), ("timescale", Value::from(0i64))]))]);
    let steps = [
        ("PUT", "/setProperty?isInterestedInDateRange", Some(pl::dict([("value", Value::from(true))]))),
        ("PUT", "/setProperty?actionAtItemEnd", Some(pl::dict([("value", Value::from(0i64))]))),
        ("POST", "/rate?value=1.000000", None),
        ("PUT", "/setProperty?forwardEndTime", Some(never.clone())),
        ("PUT", "/setProperty?reverseEndTime", Some(never)),
    ];
    for (method, uri, body) in steps {
        told(uri, &control.step(method, Some(uri), body.as_ref())?);
    }
    Ok(())
}

/// Something the receiver said on the event channel.
fn heard(shared: &Shared, event: Event) {
    let said = match event {
        Event::Said(said) => said,
        Event::Lost(why) => return shared.over(State::Left, Some(format!("the session was lost: {why}"))),
        Event::Closed => {
            if !shared.stopping() {
                shared.over(State::Left, Some("the receiver closed the session".into()));
            }
            return;
        }
    };
    shared.say(|| format!("it says: {}", brief(&said)));
    let params = pl::at(&said, &["params"]);
    let time = |key: &str| params.and_then(|p| pl::at(p, &[key])).or_else(|| pl::at(&said, &[key])).and_then(pl::seconds);
    match pl::text(&said, &["type"]) {
        Some("playbackState") => {
            if let Some(error) = params.and_then(|p| pl::at(p, &["error"])) {
                return shared.over(State::Failed, Some(format!("the receiver's player gave an error ({})", brief(error))));
            }
            let state = params.and_then(|p| pl::text(p, &["playbackState"])).or_else(|| pl::text(&said, &["name"])).unwrap_or_default().to_lowercase();
            match state.as_str() {
                "playing" => {
                    shared.started.store(true, Relaxed);
                    shared.set(|now| {
                        now.position = time("position").or_else(|| now.position_now()).or(Some(0.0));
                        now.duration = time("duration").filter(|d| *d > 0.0).or(now.duration);
                        (now.state, now.rate, now.learnt) = (State::Playing, time("rate").filter(|r| *r > 0.0).unwrap_or(1.0), Instant::now());
                    });
                }
                "paused" => shared.set(|now| {
                    now.position = time("position").or_else(|| now.position_now());
                    (now.state, now.rate, now.learnt) = (State::Paused, 0.0, Instant::now());
                }),
                "loading" => shared.set(|now| {
                    now.position = now.position_now();
                    (now.state, now.rate, now.learnt) = (State::Loading, 0.0, Instant::now());
                }),
                // (Before it has played, "stopped" is where it starts from.)
                "stopped" | "idle" | "ended" if shared.started.load(Relaxed) => {
                    let now = shared.now.lock().unwrap().clone();
                    let at_its_end = now.position_now().zip(now.duration).is_some_and(|(at, all)| at >= all - 2.0);
                    let ended = state == "ended" || params.and_then(|p| pl::text(p, &["reason"])) == Some("ended") || at_its_end;
                    shared.over(if ended { State::Ended } else { State::Left }, (!ended).then(|| "it was stopped at the receiver".to_owned()));
                }
                _ => {}
            }
        }
        // (Where it is, when that jumps: begun from a place, or sought.)
        Some("notification") if pl::text(&said, &["name"]) == Some("timeJumped") || params.and_then(|p| pl::text(p, &["name"])) == Some("timeJumped") => {
            if let Some(at) = time("position") {
                shared.set(|now| (now.position, now.learnt) = (Some(at), Instant::now()));
            }
        }
        _ => {}
    }
}

/// The session kept alive while the film plays, and (the older way) the
/// receiver asked every second how it goes; given up on if it never
/// starts.
fn keep(shared: &Shared, control: &Mutex<Control>, options: &Options, older: bool, came: Option<Box<dyn Fn() -> bool + Send>>) {
    let begun = Instant::now();
    let tick = if older { options.feedback.min(Duration::from_secs(1)) } else { options.feedback };
    let mut fed = Instant::now();
    while shared.sleeps(tick) {
        let mut control = control.lock().unwrap();
        if shared.stopping() {
            return;
        }
        let went = (|| {
            let lost = |e: pairing::Error| (!shared.stopping()).then(|| (State::Left, Some(format!("the session was lost: {e}"))));
            if fed.elapsed() >= options.feedback {
                fed = Instant::now();
                if let Err(e) = control.step("POST", Some("/feedback"), None) {
                    return Err(lost(e));
                }
            }
            if older && !shared.stopping() {
                let info = match control.rtsp.http.exchange("GET /playback-info HTTP/1.1", &[("User-Agent", AGENT)], &[]) {
                    Ok(answer) if answer.status >= 400 => return Err(Some((State::Failed, Some(format!("the receiver doesn't say how the play goes ({})", answer.status))))),
                    Ok(answer) => pl::read(&answer.body),
                    Err(e) => return Err(lost(e)),
                };
                let get = |key: &str| info.as_ref().and_then(|i| pl::at(i, &[key])).and_then(pl::seconds);
                if let Some(error) = info.as_ref().and_then(|i| pl::at(i, &["error"])) {
                    return Err(Some((State::Failed, Some(format!("the receiver's player gave an error ({})", brief(error))))));
                }
                match get("duration") {
                    // (It says how long the film is only while it has one.)
                    Some(duration) => {
                        shared.started.store(true, Relaxed);
                        shared.learnt(get("position").unwrap_or(0.0), duration, get("rate").unwrap_or(1.0));
                    }
                    None if shared.started.load(Relaxed) => return Err(Some((State::Ended, None))),
                    None => {}
                }
            }
            Ok(())
        })();
        drop(control);
        match went {
            Ok(()) => {}
            Err(Some((state, why))) => return shared.over(state, why),
            // (Lost while stopping: nothing to say.)
            Err(None) => return,
        }
        if !shared.started.load(Relaxed) && begun.elapsed() >= options.start {
            return shared.over(State::Failed, Some(never_began(came.as_ref().map(|came| came())).to_owned()));
        }
    }
}

/// Why a film never began, as far as can be told: by whether the
/// receiver came for the file (None: it isn't served from here).
pub(crate) fn never_began(came: Option<bool>) -> &'static str {
    match came {
        Some(false) => "the receiver never came for the film (is a firewall on this computer in its way?)",
        Some(true) => "the receiver fetched the film and didn't play it (not a film of a kind it plays?)",
        None => "the receiver didn't play it (can it reach that address, and is it a film of a kind it plays?)",
    }
}

/// A property list in a line, for the trace and the player's error: not
/// all of a long one.
pub(crate) fn brief(value: &Value) -> String {
    let mut text = crate::legible(&pl::line(value));
    if text.len() > 700 {
        let mut end = 700;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    text
}

fn uuid() -> String {
    let mut b = random::<16>();
    (b[6], b[8]) = (b[6] & 0x0f | 0x40, b[8] & 0x3f | 0x80);
    let h: String = b.iter().map(|b| format!("{b:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// An address for this sender to go by, as a network card's is written:
/// made up for each play (a locally-made one, by its second bit).
fn sender_id() -> String {
    let mut b = random::<6>();
    b[0] = b[0] & 0xfc | 0x02;
    b.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cast::fake::{HANG, until},
        pairing::{Setup, fake::Receiver},
    };

    /// A receiver of the test's own, paired with. Its film plays until
    /// the test ends it.
    fn paired() -> (Arc<Mutex<fake::Tv>>, Credentials) {
        let mut receiver = Receiver::new("1234");
        let credentials = Setup::begin(&mut receiver).unwrap().finish(&mut receiver, "1234", "Olo").unwrap().credentials;
        (Arc::new(Mutex::new(fake::Tv { film: HANG, ..fake::Tv::new(Arc::new(Mutex::new(receiver))) })), credentials)
    }

    /// A made-up film (an MP4 by how it begins) in a folder of the
    /// test's own.
    fn film(name: &str) -> (tempfile::TempDir, PathBuf, Vec<u8>) {
        let dir = crate::test_dir::new("olo-airplay-play-");
        let mut bytes = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41".to_vec();
        bytes.extend((0..40_000u32).map(|i| (i % 253) as u8));
        let path = dir.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        (dir, path, bytes)
    }

    fn quick() -> Options {
        Options { name: "Olo of the test".into(), wait: HANG, feedback: Duration::from_millis(50), start: HANG, ..Options::default() }
    }

    /// No keep-alive during the test.
    fn unfed() -> Options {
        Options { feedback: HANG, ..quick() }
    }

    fn playing(play: &Play) -> Now {
        let deadline = Instant::now() + HANG;
        let mut now = play.now();
        loop {
            assert!(!play.interrupted() && !now.state.over(), "play stopped before it started: {now:?}");
            if now.state == State::Playing {
                return now;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "still waiting for playback: {now:?}");
            now = play.next(&now, Some(left));
        }
    }

    /// The states it goes through until it's over, the receiver told how
    /// it `ends` once it has been seen to play.
    fn watched(play: &Play, tv: &Mutex<fake::Tv>, ends: impl Fn(&mut fake::Tv)) -> Vec<Now> {
        let mut seen = vec![play.now()];
        while !seen.last().unwrap().state.over() {
            if seen.last().unwrap().state == State::Playing {
                ends(&mut tv.lock().unwrap());
            }
            let next = play.next(seen.last().unwrap(), Some(HANG));
            assert_ne!(&next, seen.last().unwrap(), "nothing came of it");
            seen.push(next);
        }
        seen
    }

    /// The states gone through, after its loading (which may be over
    /// before the asking returns: the receiver plays when it's ready).
    fn states(seen: &[Now]) -> Vec<State> {
        let mut states: Vec<State> = seen.iter().map(|n| n.state).skip_while(|s| *s == State::Loading).collect();
        states.dedup();
        states
    }

    fn gone(address: &str) -> bool {
        let host = address.strip_prefix("http://").unwrap().split('/').next().unwrap();
        std::net::TcpStream::connect(host).is_err()
    }

    /// The newer way, from the session's setting up to the film's end:
    /// each step asked in its order, the film fetched by the receiver
    /// whole and in part from an address only it was told, the receiver's
    /// news heard and answered, the session kept alive, and all of it
    /// gone at the end.
    #[test]
    fn a_film_played_to_its_end() {
        let (tv, credentials) = paired();
        let (_dir, path, bytes) = film("A film.mp4");
        let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &quick()).unwrap();
        until("kept alive", || tv.lock().unwrap().feedbacks >= 2);
        let seen = watched(&play, &tv, |tv| tv.film = Duration::ZERO);
        assert_eq!(states(&seen), [State::Playing, State::Ended]);
        let playing = seen.iter().find(|n| n.state == State::Playing).unwrap();
        assert_eq!((playing.position, playing.duration, playing.rate), (Some(0.0), Some(600.0), 1.0));
        assert_eq!(play.fetched(), Some(bytes.len() as u64 + 10));
        drop(play);
        // What it said (what it is, loading, playing, stopped) was
        // answered. (The last answer is sent before the end is said,
        // `events.rs`; the fake reads it on a thread of its own.)
        until("its fourth answer", || tv.lock().unwrap().answered == 4);
        let tv = tv.lock().unwrap();
        assert_eq!(tv.asked[..8], ["SETUP", "GET /info", "RECORD", "SETUP streams", "command insertPlayQueueItem", "command setProperty", "command setProperty", "command setRate"]);
        assert_eq!(tv.sender, "Olo of the test");
        assert!(tv.timed, "its question of the time was answered");
        assert!(tv.fetched == bytes && tv.part == bytes[10..20], "it fetched the film, and a part of it");
        assert_eq!(tv.kind, "video/mp4");
        assert_eq!((tv.from, tv.from_time), (0.0, None));
        // The address: on the loopback as the connection was, unguessable,
        // not the file's name; and nothing answers there now.
        let address = tv.address.as_deref().unwrap();
        assert!(address.starts_with("http://127.0.0.1:") && address.ends_with("/film.mp4") && !address.contains("A%20film"), "{address}");
        assert!(gone(address));
    }

    /// A receiver that takes only the older way is asked that way: the
    /// film from a place in it, and how it goes asked each second.
    #[test]
    fn the_older_way_from_a_place_in_the_film() {
        let (tv, credentials) = paired();
        tv.lock().unwrap().commands = false;
        let (_dir, path, bytes) = film("old.mp4");
        let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &Options { from: 12.5, ..quick() }).unwrap();
        let seen = watched(&play, &tv, |tv| tv.film = Duration::ZERO);
        assert_eq!(states(&seen), [State::Playing, State::Ended]);
        let playing = seen.iter().find(|n| n.state == State::Playing).unwrap();
        assert!(playing.position.unwrap() >= 12.5 && playing.duration == Some(600.0));
        drop(play);
        let tv = tv.lock().unwrap();
        assert_eq!(tv.asked[..5], ["SETUP", "GET /info", "RECORD", "SETUP streams", "POST /play"]);
        assert_eq!(
            tv.asked[5..],
            [
                "PUT /setProperty?isInterestedInDateRange",
                "PUT /setProperty?actionAtItemEnd",
                "POST /rate?value=1.000000",
                "PUT /setProperty?forwardEndTime",
                "PUT /setProperty?reverseEndTime",
                "TEARDOWN"
            ]
        );
        assert_eq!(tv.from, 12.5);
        assert!(tv.fetched == bytes);
    }

    /// Stop while the receiver still owes an answer to /feedback.
    fn stopping_at_feedback() -> (std::io::BufReader<std::net::TcpStream>, JoinHandle<()>) {
        use std::{
            io::{BufRead as _, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let http = Http::connect(listener.local_addr().unwrap(), HANG).unwrap();
        let mut tv = BufReader::new(listener.accept().unwrap().0);
        tv.get_ref().set_read_timeout(Some(HANG)).unwrap();
        let closer = http.closer().unwrap();
        let options = quick();
        let shared = Shared::new(&options);
        let control = Arc::new(Mutex::new(Control { shared: shared.clone(), rtsp: Rtsp::new(http), session: uuid(), stream: Some("1".into()) }));
        let session = Session::start(shared.clone(), control.clone(), closer, options, false, None).unwrap();
        let play = Play::of(shared.clone(), control, Box::new(session), None);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(tv.read_line(&mut request).unwrap(), 0);
        }
        assert!(request.starts_with("POST /feedback "));
        let stopping = std::thread::spawn(move || play.stop());
        let wait = shared.changed.wait_timeout_while(shared.now.lock().unwrap(), HANG, |_| !shared.stopping()).unwrap().1;
        assert!(!wait.timed_out(), "Stop never reached the play");
        (tv, stopping)
    }

    #[test]
    fn a_failed_socket_clone_precedes_the_timing_worker() {
        // Limit only this test's child, after it has connected. With no
        // spare descriptors the first socket operation fails.
        const CHILD: &str = "OLO_TEST_AIRPLAY_NO_FILES";
        if std::env::var_os(CHILD).is_none() {
            let test = std::thread::current();
            let child = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", test.name().unwrap()]).env(CHILD, "1").output().unwrap();
            assert!(child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"), "{child:?}");
            return;
        }
        let (tv, credentials) = paired();
        let mut options = quick();
        options.trace = Some(Arc::new(|step| {
            if step == "connected, and each side proved" {
                let limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                // SAFETY: the kernel reads a valid limit. This child has no other tests.
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            }
        }));
        let result = Play::begin(fake::serve(tv), &credentials, &What::Address("https://example.org/film.mp4".into()), &options);
        assert_eq!(result.err(), Some(Error::Unexpected("a connection that cannot be interrupted")));
    }

    #[test]
    fn no_rate_change_follows_teardown() {
        let (tv, credentials) = paired();
        let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::Address("https://example.org/film.mp4".into()), &unfed()).unwrap();
        let remote = play.remote();
        remote.interrupt();
        until("the receiver got TEARDOWN", || tv.lock().unwrap().asked.iter().any(|a| a == "TEARDOWN"));
        let resume = remote.pause(false);
        let pause = remote.pause(true);
        drop(play);
        assert_eq!(tv.lock().unwrap().asked.last().map(String::as_str), Some("TEARDOWN"));
        assert!(resume.is_err() && pause.is_err());
    }

    #[test]
    fn stop_during_feedback_tears_down_the_session() {
        use std::io::{BufRead as _, Write as _};
        let (mut tv, stopping) = stopping_at_feedback();
        let ok = b"RTSP/1.0 200 OK\r\n\r\n";
        tv.get_mut().write_all(ok).unwrap();
        let mut request = String::new();
        tv.read_line(&mut request).unwrap();
        assert!(request.starts_with("TEARDOWN "), "after /feedback: {request:?}");
        tv.get_mut().write_all(ok).unwrap();
        stopping.join().unwrap();
    }

    #[test]
    fn stop_during_feedback_closes_a_silent_connection() {
        use std::io::Read as _;
        let (mut tv, stopping) = stopping_at_feedback();
        // The receiver never answers. Stop must close the socket before
        // the normal request times out.
        tv.get_ref().set_read_timeout(Some(HANG / 2)).unwrap();
        assert_eq!(tv.read(&mut [0]).unwrap(), 0);
        stopping.join().unwrap();
    }

    /// From a place, the newer way: said both ways a receiver has been
    /// found to read it. Paused and gone on with; stopped by dropping it.
    #[test]
    fn paused_gone_on_with_and_stopped() {
        let (tv, credentials) = paired();
        let (_dir, path, _) = film("long.mp4");
        let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &Options { from: 90.0, ..unfed() }).unwrap();
        let wait = Some(HANG);
        let now = playing(&play);
        assert_eq!(now.position, Some(90.0));
        // (Where it is by now: on from where it said it was.)
        assert!(now.position_now().unwrap() > 90.0);
        play.pause(true).unwrap();
        let paused = play.next(&now, wait);
        assert_eq!((paused.state, paused.rate), (State::Paused, 0.0));
        assert!(paused.position.unwrap() > 90.0);
        play.pause(false).unwrap();
        assert_eq!(play.next(&paused, wait).state, State::Playing);
        play.stop();
        let tv = tv.lock().unwrap();
        assert_eq!((tv.from, tv.from_time), (90.0, Some(90.0)));
        assert_eq!(tv.asked.last().map(String::as_str), Some("TEARDOWN"));
        assert_eq!(tv.asked.iter().filter(|a| *a == "command setRate").count(), 3);
        assert!(gone(tv.address.as_deref().unwrap()));
    }

    /// A receiver that takes the request and never comes for the film,
    /// in either way: given up on, saying so.
    #[test]
    fn one_that_never_comes_for_the_film() {
        for commands in [true, false] {
            let (tv, credentials) = paired();
            (tv.lock().unwrap().fetches, tv.lock().unwrap().commands) = (false, commands);
            let (_dir, path, _) = film("unfetched.mp4");
            let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &Options { start: Duration::from_millis(300), ..quick() }).unwrap();
            let seen = watched(&play, &tv, |_| ());
            assert_eq!(seen.iter().map(|n| n.state).collect::<Vec<_>>(), [State::Loading, State::Failed]);
            assert!(seen.last().unwrap().why.as_deref().unwrap().contains("never came for the film"), "{:?}", seen.last());
            assert_eq!(play.fetched(), Some(0));
        }
    }

    /// Someone at the receiver goes on to something else: the play is
    /// over, and says it was left.
    #[test]
    fn left_at_the_receiver() {
        let (tv, credentials) = paired();
        tv.lock().unwrap().leaves = Some(HANG);
        let (_dir, path, _) = film("left.mp4");
        let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &quick()).unwrap();
        let seen = watched(&play, &tv, |tv| tv.leaves = Some(Duration::ZERO));
        assert_eq!(states(&seen), [State::Playing, State::Left]);
        assert!(seen.last().unwrap().why.is_some());
        drop(play);
    }

    /// What can't be played is said before anything is sent, and what a
    /// receiver refuses is said as that.
    #[test]
    fn refused_here_or_there() {
        let (tv, credentials) = paired();
        let nobody: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let dir = crate::test_dir::new("olo-airplay-kinds-");
        let at = |name: &str| What::File(dir.path().join(name));
        std::fs::write(dir.path().join("film.mkv"), [0x1a, 0x45, 0xdf, 0xa3, 0, 0, 0, 0]).unwrap();
        // (Not a kind it plays, not there, not an address: nobody is asked.)
        assert!(matches!(Play::begin(nobody, &credentials, &at("film.mkv"), &quick()), Err(Error::CantPlay(why)) if why.contains("Matroska")));
        assert!(matches!(Play::begin(nobody, &credentials, &at("none.mp4"), &quick()), Err(Error::File(_))));
        assert!(matches!(Play::begin(nobody, &credentials, &at(""), &quick()), Err(Error::File(_))));
        assert!(matches!(Play::begin(nobody, &credentials, &What::Address("file:///etc/passwd".into()), &quick()), Err(Error::Address(_))));
        // Nobody there.
        let (_dir, path, _) = film("refused.mp4");
        assert!(matches!(Play::begin(nobody, &credentials, &What::File(path.clone()), &quick()), Err(Error::Receiver(pairing::Error::Io(_)))));
        // It refuses the film (the newer way, then the older).
        tv.lock().unwrap().refuses = Some(403);
        assert_eq!(Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &quick()).err(), Some(Error::Refused("to play it", 403)));
        assert_eq!(tv.lock().unwrap().asked[4..], ["command insertPlayQueueItem", "POST /play"]);
        // It doesn't know us any more.
        tv.lock().unwrap().pairing.lock().unwrap().paired.clear();
        assert_eq!(Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &quick()).err(), Some(Error::Receiver(pairing::Error::Forgotten)));
    }

    /// Something on the web is played from where it is: its address
    /// given as it is, nothing served from here.
    #[test]
    fn an_address_is_passed_on() {
        let (tv, credentials) = paired();
        tv.lock().unwrap().fetches = false;
        let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::Address("https://example.org/film.m3u8".into()), &Options { start: Duration::from_millis(200), ..quick() }).unwrap();
        assert_eq!(play.fetched(), None);
        let seen = watched(&play, &tv, |_| ());
        assert!(seen.last().unwrap().why.as_deref().unwrap().contains("can it reach that address"));
        assert_eq!(tv.lock().unwrap().address.as_deref(), Some("https://example.org/film.m3u8"));
    }

    fn said(text: &str, more: &[(&str, Value)]) -> Event {
        let mut all = vec![("type".to_owned(), Value::from(text))];
        all.extend(more.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
        Event::Said(Value::Dictionary(all.into_iter().collect()))
    }

    /// What a receiver says of its player, in the shapes it has been
    /// seen to say it.
    #[test]
    fn what_a_receiver_says_of_its_player() {
        let shared = || Shared { now: Mutex::new(Now::loading(0.0)), changed: Condvar::new(), stop: AtomicBool::new(false), started: AtomicBool::new(false), trace: None };
        let now = |s: &Shared| s.now.lock().unwrap().clone();
        let params = |state: &str, more: &[(&str, Value)]| {
            let mut all = vec![("playbackState".to_owned(), Value::from(state))];
            all.extend(more.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
            ("params", Value::Dictionary(all.into_iter().collect()))
        };

        // "Stopped" is where it starts from; then its state by name
        // alone, or in its params (which win), in any case of letters.
        let s = shared();
        heard(&s, said("playbackState", &[("name", Value::from("stopped"))]));
        assert_eq!(now(&s).state, State::Loading);
        heard(&s, said("playbackState", &[("name", Value::from("Playing"))]));
        assert_eq!((now(&s).state, now(&s).position, now(&s).rate), (State::Playing, Some(0.0), 1.0));
        heard(&s, said("playbackState", &[("name", Value::from("playing")), params("paused", &[])]));
        assert_eq!(now(&s).state, State::Paused);
        // Times as seconds or as a player's time; where it jumped to.
        heard(&s, said("playbackState", &[params("playing", &[("position", pl::time(30.0)), ("duration", Value::from(100i64)), ("rate", Value::from(2.0))])]));
        assert_eq!((now(&s).position, now(&s).duration, now(&s).rate), (Some(30.0), Some(100.0), 2.0));
        heard(&s, said("notification", &[("name", Value::from("timeJumped")), ("params", pl::dict([("position", pl::time(75.0))]))]));
        assert_eq!(now(&s).position, Some(75.0));
        // Other news changes nothing.
        heard(&s, said("updateInfo", &[]));
        assert_eq!(now(&s).state, State::Playing);
        // Stopped in the middle: left; and nothing after it counts.
        heard(&s, said("playbackState", &[params("stopped", &[])]));
        assert_eq!((now(&s).state, now(&s).rate), (State::Left, 0.0));
        heard(&s, said("playbackState", &[params("playing", &[])]));
        assert_eq!(now(&s).state, State::Left);

        // Stopped saying it ended, or at its end without saying: ended.
        let s = shared();
        heard(&s, said("playbackState", &[params("playing", &[("position", Value::from(1.0)), ("duration", Value::from(100.0))])]));
        heard(&s, said("playbackState", &[params("stopped", &[("reason", Value::from("ended"))])]));
        assert_eq!((now(&s).state, &now(&s).why), (State::Ended, &None));
        let s = shared();
        heard(&s, said("playbackState", &[params("playing", &[("position", Value::from(99.5)), ("duration", Value::from(100.0))])]));
        heard(&s, said("playbackState", &[("name", Value::from("idle"))]));
        assert_eq!(now(&s).state, State::Ended);

        // Begun from a place and not told where it is: there.
        let s = Shared { now: Mutex::new(Now::loading(42.0)), ..shared() };
        assert_eq!(now(&s).position_now(), Some(42.0));
        heard(&s, said("playbackState", &[("name", Value::from("playing"))]));
        assert_eq!(now(&s).position, Some(42.0));

        // Its player's error, and its closing the channel.
        let s = shared();
        heard(&s, said("playbackState", &[params("stopped", &[("error", pl::dict([("code", Value::from(-11828i64)), ("AV\u{1b}[2J\u{9b}31m", Value::from(true))]))])]));
        let why = now(&s).why.unwrap();
        assert!(now(&s).state == State::Failed && why.contains("-11828") && why.contains("AV") && !why.contains(char::is_control), "{why:?}");
        let s = shared();
        heard(&s, Event::Closed);
        assert_eq!(now(&s).state, State::Left);
        // (Closed because we stopped: not news.)
        let s = shared();
        s.stop.store(true, Relaxed);
        heard(&s, Event::Closed);
        assert_eq!(now(&s).state, State::Loading);
    }

    /// Whoever waits for news is woken by an interrupt, and by nothing
    /// when nothing happens.
    #[test]
    fn waiting_is_interrupted() {
        let (tv, credentials) = paired();
        let (_dir, path, _) = film("waited.mp4");
        let play = Play::begin(fake::serve(tv.clone()), &credentials, &What::File(path.clone()), &unfed()).unwrap();
        let now = playing(&play);
        assert_eq!(play.next(&now, Some(Duration::from_millis(80))), now);
        assert!(!play.interrupted());
        let remote = play.remote();
        // Keep the unbounded wait under test. The test itself must be
        // able to report a missed wake-up.
        let (ready, waiting) = mpsc::sync_channel(0);
        let listener = std::thread::spawn(move || {
            ready.send(()).unwrap();
            assert_eq!(play.next(&now, None), now);
            assert!(play.interrupted());
        });
        waiting.recv_timeout(HANG).expect("the listener never started");
        remote.interrupt();
        until("the interrupted player to wake", || listener.is_finished());
        listener.join().unwrap();
        assert_eq!(tv.lock().unwrap().asked.last().map(String::as_str), Some("TEARDOWN"));
    }
}
