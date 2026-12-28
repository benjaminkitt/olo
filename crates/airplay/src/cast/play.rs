//! A film played on a Chromecast by its address, by the app every
//! receiver has for that (Google's Default Media Receiver): it's told
//! where the film is, fetches it and plays it itself, as an AirPlay
//! receiver does, and says how it goes. A file here is served to it for
//! the length of the play, by the same server.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex, OnceLock, atomic::Ordering::Relaxed},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{App, Error, PLAYER, channel::Channel};
use crate::play::{
    self, Options, Pauses, Play, Shared, State, What,
    media::{cast_kind_at, cast_kind_of, kind_of_file},
    serve::Served,
};

/// The most kept of what the app says before ours has its number.
const EARLY: usize = 16;

pub(super) const MEDIA: &str = "urn:x-cast:com.google.cast.media";

/// Ask the receiver at `at` to play `what`, called `title` on its
/// screen. As [`Play::begin`]: it returns when the receiver has taken
/// the request, and blocks till then: off a looper.
pub fn play(at: SocketAddr, what: &What, title: &str, options: &Options) -> Result<Play, play::Error> {
    // What it is, before anything is said to anyone.
    let file = match what {
        What::File(path) => Some((path.clone(), kind_of_file(path, cast_kind_of)?)),
        What::Address(a) if a.starts_with("http://") || a.starts_with("https://") => None,
        What::Address(a) => return Err(play::Error::Address(a.clone())),
    };
    let film = Arc::new(Film { shared: Shared::new(options), app: OnceLock::new(), media: Mutex::default(), came: OnceLock::new() });
    let channel = {
        let film = film.clone();
        Channel::open(at, options.wait, options.trace.clone(), Box::new(move |said| film.heard(said)))?
    };
    let (address, kind, served) = match (file, what) {
        (Some((path, kind)), _) => {
            // (Its player is a web page: it may ask leave to read what
            // isn't from a place of its own.)
            let served = Served::start(&path, kind, channel.local().ip(), "Access-Control-Allow-Origin: *\r\nAccess-Control-Expose-Headers: Accept-Ranges, Content-Length, Content-Range\r\n")
                .map_err(|e| play::Error::File(format!("the film couldn't be served: {e}")))?;
            let _ = film.came.set(Box::new(served.came()));
            (served.url.clone(), kind.mime, Some(served))
        }
        (None, What::Address(a)) => (a.clone(), cast_kind_at(a), None),
        (None, What::File(_)) => unreachable!("a file has its kind"),
    };

    let app = App::start(&channel, PLAYER, options.wait)?;
    let _ = film.app.set(app.clone());
    let mut session = Session { channel: Arc::new(channel), app: app.clone(), film: film.clone(), keep: None };
    let live = matches!(kind, "application/x-mpegURL" | "application/dash+xml");
    let mut load = json!({
        "type": "LOAD",
        "sessionId": app.session,
        "media": {
            "contentId": address,
            "contentType": kind,
            // (A stream may have no end; it says so itself then.)
            "streamType": if live { "NONE" } else { "BUFFERED" },
            "metadata": { "metadataType": 0, "title": title },
        },
        "autoplay": true,
    });
    // (Not for a live one: its beginning may be long gone.)
    if !live || options.from > 0.0 {
        load["currentTime"] = json!(options.from);
    }
    // (Answered once it has begun to fetch the film, or given up on it.)
    let answer = session.channel.ask(&app.name, MEDIA, "requestId", load, options.start.max(options.wait))?;
    let media = match answer["type"].as_str() {
        Some("MEDIA_STATUS") => answer["status"][0]["mediaSessionId"].as_i64().ok_or(Error::Unexpected("no film in its answer"))?,
        // (Another film was asked for before this one had begun.)
        Some("LOAD_CANCELLED") => return Err(Error::Refused("to play it", "something else was played on it".into()).into()),
        Some("LOAD_FAILED") => {
            let why = match film.came() {
                Some(false) => return Err(Error::NeverCame.into()),
                Some(true) => "is it a film of a kind it plays?",
                None => "can it reach that address, and is it a film of a kind it plays?",
            };
            return Err(Error::Refused("to play it", why.into()).into());
        }
        Some(other) => return Err(Error::Refused("to play it", other.to_lowercase().replace('_', " ")).into()),
        None => return Err(Error::Unexpected("no answer to the film").into()),
    };
    film.is(media);

    // Given up on if it never begins.
    let keep = {
        let (film, start) = (film.clone(), options.start);
        std::thread::Builder::new()
            .name("cast-start".into())
            .spawn(move || {
                if !film.shared.begins(start) {
                    film.shared.over(State::Failed, Some(play::never_began(film.came()).to_owned()));
                }
            })
            .map_err(|e| Error::Unreachable(e.to_string()))?
    };
    session.keep = Some(keep);
    let control = Control { channel: session.channel.clone(), app, media, wait: options.wait };
    Ok(Play::of(film.shared.clone(), Arc::new(control), Box::new(session), served))
}

/// How the film goes, as the receiver says it.
struct Film {
    shared: Arc<Shared>,
    /// The app that plays it, once it runs.
    app: OnceLock<App>,
    media: Mutex<Media>,
    /// Whether it has come for the file, if it's served from here.
    came: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
}

/// Which film is ours: the app numbers each it's given, and one another
/// sender gave it before is said too. What it says before ours has its
/// number is kept till then.
#[derive(Default)]
struct Media {
    number: Option<i64>,
    early: VecDeque<Value>,
}

impl Film {
    /// Our film's number.
    fn is(&self, number: i64) {
        let mut media = self.media.lock().unwrap();
        media.number = Some(number);
        for status in std::mem::take(&mut media.early) {
            self.goes(&status, number);
        }
    }

    fn came(&self) -> Option<bool> {
        self.came.get().map(|came| came())
    }

    fn heard(&self, said: Option<(&str, &Value)>) {
        let left = |why: &str| {
            if !self.shared.stopping() {
                self.shared.over(State::Left, Some(why.to_owned()));
            }
        };
        let Some((from, said)) = said else { return left("the connection to the receiver was lost") };
        let Some(app) = self.app.get() else { return };
        match said["type"].as_str().unwrap_or_default() {
            "MEDIA_STATUS" if from == app.name => {
                let mut media = self.media.lock().unwrap();
                match media.number {
                    Some(number) => self.goes(said, number),
                    None => {
                        media.early.push_back(said.clone());
                        if media.early.len() > EARLY {
                            media.early.pop_front();
                        }
                    }
                }
            }
            "RECEIVER_STATUS" if !app.runs(&said["status"]) => left("the receiver went on to something else"),
            "CLOSE" if from == app.name => left("it was stopped at the receiver"),
            _ => {}
        }
    }

    /// The film `number`, as a status has it.
    fn goes(&self, said: &Value, number: i64) {
        let shared = &self.shared;
        let left = |why: &str| shared.over(State::Left, Some(why.into()));
        let Some(all) = said["status"].as_array() else { return };
        let its = |s: &Value| s["mediaSessionId"].as_i64();
        let Some(s) = all.iter().find(|s| its(s) == Some(number)) else {
            // None of ours any more: one that came after it (they're
            // numbered in turn, and what's said of one before it is only
            // late), or, once it had begun, none at all.
            if all.iter().any(|s| its(s) > Some(number)) {
                left("something else was played on the receiver");
            } else if all.is_empty() && shared.started.load(Relaxed) {
                left("it was stopped at the receiver");
            }
            return;
        };
        let state = match s["playerState"].as_str().unwrap_or_default() {
            "PLAYING" => State::Playing,
            "PAUSED" => State::Paused,
            "BUFFERING" | "LOADING" => State::Loading,
            // Not playing: at its end, or for want of a film it can play.
            "IDLE" => {
                return match s["idleReason"].as_str() {
                    Some("FINISHED") => shared.over(State::Ended, None),
                    Some("ERROR") if self.came() == Some(false) => shared.over(State::Failed, Some(play::never_began(Some(false)).into())),
                    Some("ERROR") => shared.over(State::Failed, Some("the receiver couldn't play it (is it a film of a kind it plays?)".into())),
                    Some("INTERRUPTED") => left("something else was played on the receiver"),
                    Some("CANCELLED") => left("it was stopped at the receiver"),
                    // (It's idle before it begins, too.)
                    _ if shared.started.load(Relaxed) => left("it was stopped at the receiver"),
                    _ => {}
                };
            }
            _ => return,
        };
        if state != State::Loading {
            shared.started.store(true, Relaxed);
        }
        shared.set(|now| {
            now.position = s["currentTime"].as_f64().or_else(|| now.position_now());
            now.duration = s["media"]["duration"].as_f64().filter(|d| *d > 0.0).or(now.duration);
            now.rate = if state == State::Playing { s["playbackRate"].as_f64().filter(|r| *r > 0.0).unwrap_or(1.0) } else { 0.0 };
            (now.state, now.learnt) = (state, Instant::now());
        });
    }
}

struct Control {
    channel: Arc<Channel>,
    app: App,
    media: i64,
    wait: Duration,
}

impl Pauses for Control {
    fn pause(&self, paused: bool) -> Result<(), play::Error> {
        let asked = json!({ "type": if paused { "PAUSE" } else { "PLAY" }, "mediaSessionId": self.media });
        let answer = self.channel.ask(&self.app.name, MEDIA, "requestId", asked, self.wait)?;
        match answer["type"].as_str() {
            Some("MEDIA_STATUS") => Ok(()),
            other => Err(Error::Refused(if paused { "to pause" } else { "to go on" }, other.unwrap_or_default().to_lowercase().replace('_', " ")).into()),
        }
    }
}

/// The receiver's app running for this play.
struct Session {
    channel: Arc<Channel>,
    app: App,
    film: Arc<Film>,
    keep: Option<JoinHandle<()>>,
}

impl play::Finish for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        // The film is what's stopped, by its number, and never the app:
        // another sender's may be in it by now, which the receiver may
        // not have said yet. Over, left for something else, or never
        // taken (it has no number), there's nothing of ours to stop.
        let number = self.film.media.lock().unwrap().number;
        if let Some(number) = number.filter(|_| !matches!(self.film.shared.state(), State::Ended | State::Left)) {
            let _ = self.channel.ask(&self.app.name, MEDIA, "requestId", json!({ "type": "STOP", "mediaSessionId": number }), Duration::from_secs(1));
        }
        self.channel.close();
        if let Some(keep) = self.keep.take() {
            // (Woken by `Play`'s own drop, which comes before this.)
            let _ = keep.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::{
        check,
        fake::{HANG, Tv, asked, until},
    };

    /// A film of ten thousand bytes that begins as an MP4 does, in a
    /// folder of the test's own.
    fn film() -> (tempfile::TempDir, Vec<u8>) {
        let dir = crate::test_dir::new("olo-cast-play-");
        let mut bytes = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41".to_vec();
        bytes.extend((0..10_000u32).map(|i| (i % 241) as u8));
        std::fs::write(dir.path().join("Film.mp4"), &bytes).unwrap();
        (dir, bytes)
    }

    fn quick() -> Options {
        Options { wait: HANG, start: HANG, ..Options::default() }
    }

    fn over(play: &Play) -> play::Now {
        let (mut now, began) = (play.now(), Instant::now());
        while !now.state.over() && began.elapsed() < HANG {
            now = play.next(&now, Some(HANG));
        }
        now
    }

    #[test]
    fn a_film_is_served_played_paused_and_ends() {
        let (dir, bytes) = film();
        let tv = Arc::new(Mutex::new(Tv { film: HANG, ..Tv::default() }));
        let at = crate::cast::fake::serve(tv.clone());
        assert_eq!(check(at, HANG), Ok(()));
        assert_eq!(asked(&tv), ["CLOSE"]);
        let play = play(at, &What::File(dir.path().join("Film.mp4")), "Our film", &Options { from: 30.0, ..quick() }).unwrap();
        let mut now = play.now();
        while now.state == State::Loading {
            now = play.next(&now, Some(HANG));
        }
        assert_eq!((now.state, now.position, now.duration, now.rate), (State::Playing, Some(30.0), Some(600.0), 1.0));
        let remote = play.remote();
        remote.pause(true).unwrap();
        assert_eq!((play.now().state, play.now().rate), (State::Paused, 0.0));
        remote.pause(false).unwrap();
        assert_eq!(play.now().state, State::Playing);
        tv.lock().unwrap().film = Duration::ZERO;
        let end = over(&play);
        assert_eq!((end.state, end.why), (State::Ended, None));
        drop(play);

        // (Another's film was over before ours began, and didn't end it.)
        assert_eq!(asked(&tv), ["LAUNCH CC1AD845", "LOAD", "PAUSE 7", "PLAY 7", "CLOSE"]);
        let tv = tv.lock().unwrap();
        assert_eq!((tv.fetched == bytes, &tv.part[..], tv.kind.as_str()), (true, &bytes[10..20], "video/mp4"));
        assert_eq!((&tv.load["media"]["metadata"]["title"], &tv.load["media"]["contentType"], &tv.load["currentTime"]), (&json!("Our film"), &json!("video/mp4"), &json!(30.0)));
    }

    /// A live film is joined where it is, unless a time is asked for. It
    /// has no end either: stopped here, it's stopped there, and nothing
    /// else that's in the app is.
    #[test]
    fn a_live_film_has_no_beginning() {
        for (from, said) in [(0.0, Value::Null), (90.0, json!(90.0))] {
            let tv = Arc::new(Mutex::new(Tv { film: HANG, ..Tv::default() }));
            let live = What::Address("http://127.0.0.1:9/live.m3u8".into());
            drop(play(crate::cast::fake::serve(tv.clone()), &live, "Live", &Options { from, ..quick() }).unwrap());
            assert_eq!(asked(&tv), ["LAUNCH CC1AD845", "LOAD", "STOP 7", "CLOSE"]);
            assert_eq!(tv.lock().unwrap().load["currentTime"], said);
        }
    }

    /// Whatever the app says before the film has its number, only the
    /// last of it is kept.
    #[test]
    fn what_is_said_early_is_bounded() {
        let film = Film { shared: Shared::new(&quick()), app: OnceLock::new(), media: Mutex::default(), came: OnceLock::new() };
        let _ = film.app.set(App { session: "s".into(), name: "a".into(), joined: false });
        for n in 0..1000 {
            film.heard(Some(("a", &json!({ "type": "MEDIA_STATUS", "status": [{ "mediaSessionId": 1, "playerState": "PLAYING", "currentTime": n }] }))));
        }
        assert_eq!(film.media.lock().unwrap().early.len(), EARLY);
        film.is(1);
        assert_eq!(film.shared.state(), State::Playing);
    }

    /// Another sender's film begins in the same app once this one is
    /// over: it isn't stopped as this play ends, though this computer
    /// hasn't heard of it yet.
    #[test]
    fn a_film_after_this_one_plays_on() {
        let (dir, _) = film();
        let after = vec![json!([{ "mediaSessionId": 7, "playerState": "IDLE", "idleReason": "FINISHED" }]), json!([{ "mediaSessionId": 8, "playerState": "PLAYING" }])];
        let tv = Arc::new(Mutex::new(Tv { ends: after, ..Tv::default() }));
        // (What's said of the other is held as it's read, till this play
        // has said goodbye.)
        let theirs = tv.clone();
        let held = move |line: &str| {
            if line.contains("\"mediaSessionId\":8") {
                until("it says goodbye", || theirs.lock().unwrap().asked.last().is_some_and(|a| a == "CLOSE"));
            }
        };
        let options = Options { trace: Some(Arc::new(held)), ..quick() };
        let play = play(crate::cast::fake::serve(tv.clone()), &What::File(dir.path().join("Film.mp4")), "It", &options).unwrap();
        assert_eq!(over(&play).state, State::Ended);
        drop(play);
        assert_eq!(asked(&tv), ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
    }

    #[test]
    fn what_goes_wrong_is_said() {
        let (dir, _) = film();
        let what = What::File(dir.path().join("Film.mp4"));
        let try_on = |tv: Tv, options: Options| {
            let tv = Arc::new(Mutex::new(tv));
            let at = crate::cast::fake::serve(tv.clone());
            let ended = play(at, &what, "It", &options).map(|p| over(&p)).map(|n| (n.state, n.why.unwrap_or_default())).map_err(|e| e.to_string());
            (ended, asked(&tv))
        };
        // It won't have the film. Its app is left as it is, though it was
        // started for this: another sender's film may be in it by now.
        let (ended, asked) = try_on(Tv { refuses: true, ..Tv::default() }, quick());
        assert_eq!(ended, Err("the receiver refused to play it (is it a film of a kind it plays?)".into()));
        assert_eq!(asked, ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
        // It never came for it: that's what is said.
        let (ended, _) = try_on(Tv { refuses: true, fetches: false, ..Tv::default() }, quick());
        assert_eq!(ended, Err(play::never_began(Some(false)).into()));
        // It has no such app; or asks whoever is there, who says no.
        let (ended, asked) = try_on(Tv { without: Some(PLAYER.into()), ..Tv::default() }, quick());
        assert_eq!((ended, asked.len()), (Err("the receiver refused to start (not_found)".into()), 2));
        let (ended, _) = try_on(Tv { declines: true, ..Tv::default() }, quick());
        assert_eq!(ended, Err("the receiver refused to start (cancelled)".into()));
        // The film is gone from the app, or another is in its place, with
        // no reason given: the app isn't this film's to stop.
        for (status, why) in [
            (json!([]), "it was stopped at the receiver"),
            (json!([{ "mediaSessionId": 7, "playerState": "IDLE" }]), "it was stopped at the receiver"),
            (json!([{ "mediaSessionId": 8, "playerState": "PLAYING" }]), "something else was played on the receiver"),
        ] {
            let (ended, asked) = try_on(Tv { ends: vec![status], ..Tv::default() }, quick());
            assert_eq!(ended, Ok((State::Left, why.into())));
            assert_eq!(asked, ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
        }
        // It gives up on it after it said it had begun: because of the
        // film, or without ever coming for it.
        for (fetches, why) in [(true, "the receiver couldn't play it (is it a film of a kind it plays?)"), (false, play::never_began(Some(false)))] {
            let gone = json!([{ "mediaSessionId": 7, "playerState": "IDLE", "idleReason": "ERROR" }]);
            let (ended, _) = try_on(Tv { fetches, ends: vec![gone], ..Tv::default() }, quick());
            assert_eq!(ended, Ok((State::Failed, why.into())));
        }
        // It takes the film, and never comes for it.
        let (ended, _) = try_on(Tv { fetches: false, ..Tv::default() }, Options { start: Duration::from_millis(50), ..quick() });
        assert_eq!(ended, Ok((State::Failed, play::never_began(Some(false)).into())));
        // Someone plays something else on it: that isn't stopped.
        let (ended, asked) = try_on(Tv { leaves: true, ..Tv::default() }, quick());
        assert_eq!(ended, Ok((State::Left, "the receiver went on to something else".into())));
        assert_eq!(asked, ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
        // Another film asked for while it takes this one.
        let (ended, asked) = try_on(Tv { cancels: true, ..Tv::default() }, quick());
        assert_eq!(ended, Err("the receiver refused to play it (something else was played on it)".into()));
        assert_eq!(asked, ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
        // In another sender's app: left as it was, whether this film is
        // taken or not.
        let (ended, asked) = try_on(Tv { busy: true, refuses: true, ..Tv::default() }, quick());
        assert!(ended.is_err());
        assert_eq!(asked, ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
        let (ended, asked) = try_on(Tv { busy: true, ..Tv::default() }, quick());
        assert_eq!(ended, Ok((State::Ended, String::new())));
        assert_eq!(asked, ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
        // No one there; and a server that isn't a receiver.
        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(matches!(play(nobody, &what, "It", &quick()), Err(play::Error::Cast(Error::Unreachable(_)))));
        assert!(matches!(play(nobody, &What::Address("ftp://e.example/a".into()), "It", &quick()), Err(play::Error::Address(_))));
    }
}
