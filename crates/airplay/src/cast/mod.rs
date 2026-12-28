//! Google Cast: a Chromecast, or a television or speaker with it built
//! in, asked to play a film ([`play`]) or shown a screen live
//! (`mirror`), as AirPlay's receivers are, by the same program and from
//! the same menus.
//!
//! What's said is Google's Cast v2, as Google's own open sender has it
//! (Open Screen, in Chromium: `cast/protocol` and `cast/streaming`),
//! written here from that. A receiver announces itself by mDNS
//! (`_googlecast._tcp`), takes a TLS connection ([`channel`]) and runs
//! *apps*: it's asked to run one of its own two that matter here, the
//! one that plays a film by its address and the one that shows what a
//! sender streams, and that app is then spoken to by the name it's
//! given. There is no pairing: any sender on its network may use it.

pub(crate) mod channel;
#[doc(hidden)]
pub mod fake;
pub(crate) mod message;
#[cfg(feature = "show")]
pub mod mirror;
mod play;
#[cfg(feature = "show")]
pub(crate) mod rtcp;
#[cfg(feature = "show")]
pub(crate) mod rtp;
#[cfg(feature = "show")]
pub(crate) mod stream;

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use self::channel::{Channel, RECEIVER, RECEIVERS};
pub use self::play::play;

/// Cast's service, as receivers announce it.
pub const SERVICE: &str = "_googlecast._tcp";
/// The port a receiver listens on, where none is said.
pub const PORT: u16 = 8009;

/// The apps every receiver has: Google's own names for them. The one
/// that plays a film by its address, and the ones that show what a
/// sender streams (with a picture, and without).
const PLAYER: &str = "CC1AD845";
#[cfg(feature = "show")]
const SCREEN: &str = "0F5096E8";

/// How long an app has to start (a receiver may load it from the web,
/// and a television may ask whoever is in front of it).
const START: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The receiver couldn't be reached.
    Unreachable(String),
    /// The connection was open, and is over.
    Closed,
    /// It didn't answer in time.
    Silent,
    /// It said no: to what, and why, as it says it.
    Refused(&'static str, String),
    /// It gave up on a film served from here without coming for it.
    NeverCame,
    /// It answered a step with something that isn't that step's answer.
    Unexpected(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unreachable(e) => write!(f, "the receiver couldn't be reached: {e}"),
            Error::Closed => write!(f, "the receiver closed the connection"),
            Error::Silent => write!(f, "the receiver didn't answer in time"),
            Error::NeverCame => f.write_str(crate::play::never_began(Some(false))),
            Error::Refused(what, why) if why.is_empty() => write!(f, "the receiver refused {what}"),
            Error::Refused(what, why) => write!(f, "the receiver refused {what} ({})", crate::legible(why)),
            Error::Unexpected(what) => write!(f, "the receiver answered with something unexpected ({what})"),
        }
    }
}

impl std::error::Error for Error {}

/// An app running on the receiver: its session, and what it's called
/// there. Told to stop when dropped by whoever began it ([`App::stop`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct App {
    pub session: String,
    pub name: String,
    /// It ran before it was asked for: another sender's is on it, and
    /// it isn't this one's to stop until this one's is.
    pub joined: bool,
}

/// The app `id` as the receiver's status has it running.
fn running(status: &Value, id: &str) -> Option<App> {
    let app = status["applications"].as_array()?.iter().find(|a| a["appId"].as_str() == Some(id))?;
    let text = |k: &str| app[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    Some(App { session: text("sessionId")?, name: text("transportId")?, joined: false })
}

impl App {
    /// Have the receiver run the app `id`, and speak to it. (`wait`: for
    /// what it runs already.)
    fn start(channel: &Channel, id: &str, wait: Duration) -> Result<App, Error> {
        // One already running is another sender's. The receiver may start
        // it again, a session of its own, or give this sender the same.
        let before = running(&channel.ask(RECEIVER, RECEIVERS, "requestId", json!({ "type": "GET_STATUS" }), wait)?["status"], id);
        let (begun, start) = (Instant::now(), START.max(wait));
        let answer = channel.ask(RECEIVER, RECEIVERS, "requestId", json!({ "type": "LAUNCH", "appId": id }), start)?;
        let refused = |said: &Value| Error::Refused("to start", said["reason"].as_str().unwrap_or_default().to_lowercase());
        if matches!(answer["type"].as_str(), Some("LAUNCH_ERROR" | "INVALID_REQUEST")) {
            return Err(refused(&answer));
        }
        // Its answer has the app in it, or a status soon after does: one
        // with a new session, or that says it's the answer too. (Or it
        // says no after all: some ask the person in front of it first.)
        let new = |s: &Value| running(&s["status"], id).filter(|a| before.as_ref() != Some(a) || s["requestId"] == answer["requestId"]);
        let mut app = match running(&answer["status"], id) {
            Some(app) => app,
            None => channel.status(start.saturating_sub(begun.elapsed()), |s| channel.refused().map(|said| Err(refused(&said))).or_else(|| new(s).map(Ok)))??,
        };
        app.joined = before.is_some_and(|b| b.session == app.session);
        channel.connect(&app.name)?;
        Ok(app)
    }

    /// Stop it there, with all that's in it: for a screen, whose app has
    /// no other end. (Nothing is waited for: the connection may go right
    /// after.)
    #[cfg(feature = "show")]
    fn stop(&self, channel: &Channel) {
        let _ = channel.ask(RECEIVER, RECEIVERS, "requestId", json!({ "type": "STOP", "sessionId": self.session }), Duration::from_secs(1));
    }

    /// Whether it's still running, by a status the receiver sends.
    fn runs(&self, status: &Value) -> bool {
        status["applications"].as_array().is_some_and(|all| all.iter().any(|a| a["sessionId"].as_str() == Some(&self.session)))
    }
}

/// Whether a Cast receiver answers at `at`. Blocks: off a looper.
pub fn check(at: SocketAddr, wait: Duration) -> Result<(), Error> {
    let channel = Channel::open(at, wait, None, Box::new(|_| {}))?;
    let status = channel.ask(RECEIVER, RECEIVERS, "requestId", json!({ "type": "GET_STATUS" }), wait)?;
    if status["type"].as_str() == Some("RECEIVER_STATUS") { Ok(()) } else { Err(Error::Unexpected("not its status")) }
}
