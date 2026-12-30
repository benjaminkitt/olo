//! A film played on an older receiver by its address: told where it is
//! (`POST /play`), the receiver fetches it and plays it itself, and is
//! asked every second how it goes (`GET /playback-info`), there being
//! nothing it says by itself.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::Ordering::Relaxed,
        mpsc::{Receiver, channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use plist::Value;

use super::{BPLIST, Credentials, Link};
use crate::{
    pairing::{self, Closer},
    play::{Error, Finish, Options, Pauses, Play, Shared, State, StopError, What, brief, kind_of, lists as pl, media, never_began, serve::Served},
};

/// How often it's asked how the film goes.
const EVERY: Duration = Duration::from_secs(1);
/// This near its end, a film that stops has ended.
const NEAR: f64 = 2.0;

/// Ask the receiver at `at` to play what is at `address`; again if it
/// answers that something went wrong in it (it sometimes does, and then
/// takes it).
pub(super) fn ask_to_play(link: &mut Link, address: &str, retry: impl Fn(Duration) -> bool) -> Result<(), Error> {
    let session = link.session.clone();
    let body = pl::write(&pl::dict([("Content-Location", Value::from(address)), ("Start-Position", Value::from(0.0)), ("X-Apple-Session-ID", Value::from(session))]));
    for last in [false, false, true] {
        match link.ask("POST", "/play", BPLIST, &body)?.status {
            500 if !last && retry(Duration::from_secs(1)) => {}
            status if status >= 300 => return Err(Error::Refused("to play it", status)),
            _ => break,
        }
    }
    Ok(())
}

impl Pauses for Mutex<Link> {
    fn pause(&self, paused: bool) -> Result<(), Error> {
        let answer = self.lock().unwrap().ask("POST", &format!("/rate?value={:.6}", if paused { 0.0 } else { 1.0 }), "", &[])?;
        if answer.status < 300 { Ok(()) } else { Err(Error::Refused(if paused { "to pause" } else { "to go on" }, answer.status)) }
    }
}

/// Why nothing plays though it was taken. (AirScreen says it takes it
/// while a phone won't let it open its player: with the screen off, or
/// another app in front.)
pub(super) const NEVER_CAME: &str = "the receiver took it and never came for it (is its app open in front there, or is a firewall on this computer in its way?)";

/// How long the goodbye may take.
const GOODBYE: Duration = Duration::from_secs(2);

struct Session {
    closer: Closer,
    keep: JoinHandle<()>,
    stopped: Receiver<Result<u16, pairing::Error>>,
}

impl Finish for Session {
    fn finish(self: Box<Self>) -> Result<(), StopError> {
        // The pending poll and /stop share one deadline. Closing the
        // socket wakes the worker if either answer is missing.
        let result = self.stopped.recv_timeout(GOODBYE);
        self.closer.close();
        let _ = self.keep.join();
        match result {
            Ok(Ok(200..=299)) => Ok(()),
            Ok(Ok(status)) => Err(StopError::Refused(status)),
            Ok(Err(e)) => Err(StopError::Unconfirmed(Some(e))),
            Err(_) => Err(StopError::Unconfirmed(None)),
        }
    }
}

/// Ask the receiver at `at`, paired with (`credentials`), to play `what`.
/// As [`Play::begin`]: it returns when the receiver has taken the
/// request, and blocks till then: off a looper.
pub fn play(at: SocketAddr, credentials: &Credentials, what: &What, options: &Options) -> Result<Play, Error> {
    // What it is, before anything is said to anyone.
    let file = match what {
        What::File(path) => Some(media::open_file(path, kind_of)?),
        What::Address(a) if a.starts_with("http://") || a.starts_with("https://") => None,
        What::Address(a) => return Err(Error::Address(a.clone())),
    };
    let shared = Shared::new(options);
    let mut link = Link::controlled(at, credentials, options.wait)?;
    shared.say(|| credentials.connected());
    let (address, served) = match (file, what) {
        (Some((file, kind)), _) => {
            let here = link.local().ok_or(Error::Unexpected("a connection without its ends"))?;
            let served = Served::start(file, kind, here.ip(), "").map_err(|e| Error::File(format!("the film couldn't be served: {e}")))?;
            (served.url.clone(), Some(served))
        }
        (None, What::Address(a)) => (a.clone(), None),
        (None, What::File(_)) => unreachable!("a file has its kind"),
    };
    let closer = link.closer().ok_or(Error::Unexpected("the playback connection cannot be interrupted"))?;
    ask_to_play(&mut link, &address, |delay| {
        std::thread::sleep(delay);
        true
    })?;
    shared.say(|| "POST /play: taken".to_owned());
    let link = Arc::new(Mutex::new(link));
    let (says, stopped) = channel();
    let came = served.as_ref().map(|s| Box::new(s.came()) as Box<dyn Fn() -> bool + Send>);
    let (theirs, with, options) = (shared.clone(), link.clone(), options.clone());
    let keeping = move || {
        keep(&theirs, &with, &options, came);
        let mut link = with.lock().unwrap();
        link.wait(GOODBYE);
        let status = link.ask("POST", "/stop", "", &[]).map(|a| a.status);
        theirs.say(|| format!("POST /stop: {}", status.as_ref().map_or_else(|e| e.to_string(), u16::to_string)));
        let _ = says.send(status);
    };
    let keep = std::thread::Builder::new().name("airplay-keep".into()).spawn(keeping).map_err(|e| Error::Receiver(pairing::Error::Io(e.to_string())))?;
    let session = Session { closer, keep, stopped };
    Ok(Play::of(shared, link, Box::new(session), served))
}

/// The receiver asked how the film goes, until it's over or stopped.
fn keep(shared: &Shared, link: &Mutex<Link>, options: &Options, came: Option<Box<dyn Fn() -> bool + Send>>) {
    let begun = Instant::now();
    let mut from = (options.from > 0.0).then_some(options.from);
    while shared.sleeps(options.feedback.min(EVERY)) {
        let mut link = link.lock().unwrap();
        if shared.stopping() {
            return;
        }
        let asked = how(shared, &mut link, &mut from);
        // (Let go before it's said: who hears that it's over may drop the
        // play at once, and its goodbye needs the connection.)
        drop(link);
        match asked {
            Ok(None) => {}
            Ok(Some((state, why))) => return shared.over(state, why),
            Err(_) if shared.stopping() => return,
            Err(e) if !shared.started.load(Relaxed) || from.is_some() || matches!(e, pairing::Error::AnotherCode) => return shared.over(State::Failed, Some(e.to_string())),
            Err(e) => return shared.over(State::Left, Some(format!("the session was lost: {e}"))),
        }
        if !shared.started.load(Relaxed) && begun.elapsed() >= options.start {
            let why = match came.as_ref().map(|came| came()) {
                Some(false) => NEVER_CAME,
                came => never_began(came),
            };
            return shared.over(State::Failed, Some(why.to_owned()));
        }
    }
}

/// How it goes, asked once; how it ended, if it has. `from`: where it's
/// to begin, till it has been sent there. (Where `/play` takes it from is
/// a share of a length nobody knows yet, so it's sent there once it
/// plays.)
fn how(shared: &Shared, link: &mut Link, from: &mut Option<f64>) -> Result<Option<(State, Option<String>)>, pairing::Error> {
    let answer = link.ask("GET", "/playback-info", "", &[])?;
    if !(200..300).contains(&answer.status) {
        return Ok(Some((State::Failed, Some(format!("the receiver doesn't say how the play goes ({})", answer.status)))));
    }
    let info = pl::read(&answer.body);
    let get = |key: &str| info.as_ref().and_then(|i| pl::at(i, &[key])).and_then(pl::seconds);
    if let Some(error) = info.as_ref().and_then(|i| pl::at(i, &["error"])) {
        return Ok(Some((State::Failed, Some(format!("the receiver's player gave an error ({})", brief(error))))));
    }
    // (It says how long the film is only while it has one.)
    let Some(duration) = get("duration").filter(|d| *d > 0.0) else {
        if !shared.started.load(Relaxed) {
            return Ok(None);
        }
        let ended = near_its_end(shared);
        return Ok(Some((if ended { State::Ended } else { State::Left }, (!ended).then(|| "it was stopped at the receiver".to_owned()))));
    };
    if let Some(at) = *from {
        // Stop may have arrived while the receiver answered /playback-info.
        if shared.stopping() {
            return Ok(None);
        }
        let status = link.ask("POST", &format!("/scrub?position={at:.6}"), "", &[])?.status;
        if !(200..300).contains(&status) {
            return Ok(Some((State::Failed, Some(format!("the receiver refused to seek ({status})")))));
        }
        *from = None;
        return Ok(None);
    }
    shared.started.store(true, Relaxed);
    let (at, rate) = (get("position").unwrap_or(0.0), get("rate").unwrap_or(1.0));
    // (AirScreen stays at the end of a film it has played, and says that
    // it's playing.)
    if at >= duration && rate > 0.0 {
        return Ok(Some((State::Ended, None)));
    }
    shared.learnt(at, duration, rate);
    Ok(None)
}

fn near_its_end(shared: &Shared) -> bool {
    let now = shared.now();
    now.position_now().zip(now.duration).is_some_and(|(at, all)| at >= all - NEAR)
}

#[cfg(test)]
mod tests {
    use super::{super::fake, *};
    use crate::{cast::fake::HANG, play::Now};

    fn film() -> (tempfile::TempDir, std::path::PathBuf, Vec<u8>) {
        let dir = crate::test_dir::new("olo-airplay-older-");
        let mut bytes = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41".to_vec();
        bytes.extend((0..40_000u32).map(|i| (i % 253) as u8));
        let path = dir.path().join("A film.mp4");
        std::fs::write(&path, &bytes).unwrap();
        (dir, path, bytes)
    }

    fn quick() -> Options {
        Options { wait: HANG, feedback: Duration::from_millis(20), start: HANG, ..Options::default() }
    }

    fn until(play: &Play, is: impl Fn(&Now) -> bool) -> Now {
        let mut now = play.now();
        while !is(&now) {
            assert!(!now.state.over(), "{now:?}");
            let next = play.next(&now, Some(HANG));
            assert_ne!(next, now, "nothing came of it");
            now = next;
        }
        now
    }

    const POLL_LIMIT: Duration = Duration::from_secs(5);

    fn first_poll(from: f64) -> (Play, std::net::TcpStream) {
        let (tv, at, credentials) = fake::paired("1234");
        let (_dir, path, _) = film();
        let (send, poll) = channel();
        tv.lock().unwrap().poll = Some(send);
        let options = Options { from, wait: POLL_LIMIT, start: POLL_LIMIT, ..quick() };
        let play = play(at, &credentials, &What::File(path), &options).unwrap();
        let stream = poll.recv_timeout(POLL_LIMIT).expect("first poll after /play");
        stream.set_read_timeout(Some(POLL_LIMIT)).unwrap();
        stream.set_write_timeout(Some(POLL_LIMIT)).unwrap();
        (play, stream)
    }

    fn answer_poll(stream: &mut std::net::TcpStream, rate: f64) {
        use std::io::Write as _;
        let info = pl::write(&pl::dict([("duration", Value::from(600.0)), ("position", Value::from(5.0)), ("rate", Value::from(rate))]));
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", info.len()).unwrap();
        stream.write_all(&info).unwrap();
    }

    #[test]
    fn an_invalid_rate_does_not_pause_the_film() {
        let (play, mut stream) = first_poll(0.0);
        let loading = play.now();
        answer_poll(&mut stream, f64::NAN);
        let now = play.next(&loading, Some(POLL_LIMIT));
        play.remote().interrupt();
        drop(stream);
        assert_eq!((now.state, now.rate), (State::Playing, 1.0));
    }

    #[test]
    fn stopping_during_the_first_poll_cancels_the_seek() {
        use std::io::Write as _;
        let (play, mut stream) = first_poll(90.0);
        play.remote().interrupt();
        answer_poll(&mut stream, 1.0);
        assert!(fake::asked_to_stop(&mut stream));
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
        play.finish().unwrap();
    }

    fn stop_during_poll(wait: Duration) -> (Play, std::net::TcpStream, Arc<Mutex<fake::Tv>>) {
        let (tv, at, credentials) = fake::paired("1234");
        let (_dir, path, _) = film();
        let options = Options { wait, ..quick() };
        let play = play(at, &credentials, &What::File(path), &options).unwrap();
        until(&play, |n| n.state == State::Playing);
        let (send, poll) = channel();
        tv.lock().unwrap().poll = Some(send);
        let stream = poll.recv_timeout(POLL_LIMIT).expect("poll while playing");
        stream.set_read_timeout(Some(POLL_LIMIT)).unwrap();
        stream.set_write_timeout(Some(POLL_LIMIT)).unwrap();
        play.remote().interrupt();
        (play, stream, tv)
    }

    #[test]
    fn a_failed_poll_does_not_undo_a_confirmed_stop() {
        use std::io::Write as _;
        let (play, mut stream, _tv) = stop_during_poll(POLL_LIMIT);
        let playing = play.now();
        stream.write_all(b"HTTP/1.1 500 Failed\r\nContent-Length: 0\r\n\r\n").unwrap();
        // By the time /stop arrives, the sender has handled the failed poll.
        assert!(fake::asked_to_stop(&mut stream));
        assert_eq!(play.now(), playing);
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
        play.finish().unwrap();
    }

    #[test]
    fn a_late_poll_cannot_confirm_a_stop() {
        use std::io::Write as _;
        let (play, mut stream, tv) = stop_during_poll(Duration::from_secs(1));
        let stopping = std::thread::spawn(move || play.finish());
        // Withhold the poll reply until the sender closes the connection
        // or tries to reuse it. Only the poll gets a 200.
        let reused = fake::asked_to_stop(&mut stream);
        if reused {
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\nHTTP/1.1 500 Failed\r\nContent-Length: 0\r\n\r\n").unwrap();
        }
        let result = stopping.join().unwrap();
        assert!(matches!(result, Err(StopError::Unconfirmed(_))), "{result:?}");
        assert!(!reused);
        assert!(tv.lock().unwrap().playing);
    }

    #[test]
    fn a_refused_playback_check_is_reported() {
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().refuse = Some("/playback-info");
        assert!(matches!(super::super::check(at, &credentials, HANG), Err(pairing::Error::Status(500))));
    }

    #[test]
    fn a_new_code_during_playback_is_an_error_even_after_starting() {
        for started in [false, true] {
            let (tv, at, credentials) = fake::paired("1234");
            let link = Link::controlled(at, &credentials, HANG).unwrap();
            tv.lock().unwrap().code = "5678".into();
            let options = Options { from: if started { 0.0 } else { 90.0 }, ..quick() };
            let shared = Shared::new(&options);
            shared.started.store(started, Relaxed);
            keep(&shared, &Mutex::new(link), &options, None);
            assert_eq!(shared.now().state, State::Failed);
            assert_eq!(shared.now().why, Some(pairing::Error::AnotherCode.to_string()));
        }
    }

    #[test]
    fn a_refused_initial_seek_does_not_start_at_the_beginning() {
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().refuse = Some("/scrub");
        tv.lock().unwrap().lose_reply = Some("/stop");
        let (_dir, path, _) = film();
        let play = play(at, &credentials, &What::File(path), &Options { from: 90.0, ..quick() }).unwrap();
        let now = until(&play, |n| n.state.over() || n.state == State::Playing);
        assert_eq!(now.state, State::Failed);
        assert!(matches!(play.finish(), Err(StopError::Unconfirmed(_))));
        assert!(now.why.unwrap().contains("500"));
    }

    #[test]
    fn a_film_played_to_its_end() {
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().film = 100.0;
        let (_dir, path, bytes) = film();
        let play = play(at, &credentials, &What::File(path), &quick()).unwrap();
        let playing = until(&play, |n| n.state == State::Playing);
        assert_eq!(playing.duration, Some(100.0));
        tv.lock().unwrap().refuse = Some("/stop");
        tv.lock().unwrap().speed = 1e6;
        assert_eq!(until(&play, |n| n.state.over()).state, State::Ended);
        assert_eq!(play.finish(), Err(StopError::Refused(500)));
        let tv = tv.lock().unwrap();
        assert_eq!((tv.fetched[0].0.as_str(), &tv.fetched[0].1), ("film.mp4", &bytes));
        assert_eq!(tv.asked.last().map(String::as_str), Some("POST /stop"));
    }

    /// From a place in it; paused and gone on with; and stopped there
    /// when it's dropped, which takes the code it shows.
    #[test]
    fn from_a_place_paused_and_stopped() {
        let (tv, at, credentials) = fake::paired("1234");
        let (_dir, path, _) = film();
        let play = play(at, &credentials, &What::File(path), &Options { from: 90.0, ..quick() }).unwrap();
        until(&play, |n| n.state == State::Playing && n.position.is_some_and(|p| (90.0..120.0).contains(&p)));
        play.pause(true).unwrap();
        until(&play, |n| n.state == State::Paused);
        play.pause(false).unwrap();
        until(&play, |n| n.state == State::Playing);
        assert!(tv.lock().unwrap().playing);
        play.stop();
        let tv = tv.lock().unwrap();
        assert!(!tv.playing, "{:?}", tv.asked);
        assert_eq!(tv.asked.iter().filter(|a| a.starts_with("POST /scrub")).collect::<Vec<_>>(), ["POST /scrub?position=90.000000"]);
    }

    /// One that says it plays it and never comes for it, as an app that
    /// isn't in front does.
    #[test]
    fn one_that_never_comes() {
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().fetches = false;
        let (_dir, path, _) = film();
        let play = play(at, &credentials, &What::File(path), &Options { start: Duration::from_millis(200), ..quick() }).unwrap();
        let over = play.next(&play.now(), Some(HANG));
        assert_eq!((over.state, over.why.as_deref()), (State::Failed, Some(NEVER_CAME)));
    }

    /// One that forgets the film once it has ended, as an Apple TV does:
    /// it has played to its end, and wasn't stopped.
    #[test]
    fn one_that_lets_go_at_the_end() {
        let (tv, at, credentials) = fake::paired("1234");
        (tv.lock().unwrap().film, tv.lock().unwrap().speed) = (91.0, 0.0);
        let (_dir, path, _) = film();
        let play = play(at, &credentials, &What::File(path), &Options { from: 90.0, ..quick() }).unwrap();
        until(&play, |n| n.state == State::Playing && n.position.is_some_and(|p| p >= 90.0));
        tv.lock().unwrap().close();
        assert_eq!(until(&play, |n| n.state.over()).state, State::Ended);
    }

    /// Someone there closes the film in the middle of it.
    #[test]
    fn stopped_at_the_receiver() {
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().refuse = Some("/stop");
        let (_dir, path, _) = film();
        let play = play(at, &credentials, &What::File(path), &quick()).unwrap();
        until(&play, |n| n.state == State::Playing);
        tv.lock().unwrap().close();
        let over = until(&play, |n| n.state.over());
        assert_eq!((over.state, over.why.as_deref()), (State::Left, Some("it was stopped at the receiver")));
        assert_eq!(play.finish(), Err(StopError::Refused(500)));
    }
}
