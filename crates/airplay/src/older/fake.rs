//! An older receiver of a test's own, on the loopback, as AirScreen has
//! been found to be: it pairs the older way, answers nothing that names
//! no session, and asks for its code as a password before it says how a
//! film goes or stops one. It fetches what it's given and "plays" it, a
//! film or a list that's still being made. It shows nothing: it keeps
//! what it was asked and what it fetched, for the test to look at.

use std::{
    io::{Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use aes::cipher::{KeyIvInit as _, StreamCipher as _};
use aes_gcm::aead::Aead as _;
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::{Signer as _, SigningKey};
use plist::Value;

use super::{
    asked, authorization,
    pairing::{Ctr, made, sealing},
};
use crate::{
    cast::fake::HANG,
    pairing::{
        hap::{random, signed_by},
        srp,
    },
    play::{events::request, lists as pl},
};

const NONCE: &str = "a-nonce-of-the-test";

pub struct Tv {
    /// Answer requests for this path with HTTP 500.
    pub refuse: Option<&'static str>,
    /// Close the control connection instead of sending this reply.
    pub lose_reply: Option<&'static str>,
    /// Hand the connection to the test on the next poll of a playing
    /// film. The same request checks the connection before /play.
    pub poll: Option<std::sync::mpsc::Sender<TcpStream>>,
    /// The code it shows.
    pub code: String,
    signing: SigningKey,
    /// The keys of who it's paired with.
    pub paired: Vec<[u8; 32]>,
    /// It gives its own key in pairing (not every one may).
    pub gives_its_key: bool,
    /// Substitute a test reply for the last step of pairing.
    pub key_reply: Option<Vec<u8>>,
    /// End the final HTTP reply by closing the connection.
    pub close_key_reply: bool,
    /// It proves that it knows the code it shows (one that took another's
    /// place can't).
    pub proves: bool,
    /// It asks for its code as a password.
    pub password: bool,
    /// It comes for what it's told to play.
    pub fetches: bool,
    /// How long the film it plays is said to be, and how fast it goes
    /// through it (seconds of film a second).
    pub film: f64,
    pub speed: f64,
    /// Someone there stops the screen it shows.
    pub leaves: bool,
    /// What it was asked, in order.
    pub asked: Vec<String>,
    /// The film it fetched, or the segments of a list, by name.
    pub fetched: Vec<(String, Vec<u8>)>,
    /// The list, as it was last.
    pub list: String,
    /// It's playing (a list too: till that has ended).
    pub playing: bool,
    /// What plays: where it was, when, and how fast it goes.
    film_at: Option<(f64, Instant, f64)>,
}

impl Tv {
    pub fn new(code: &str) -> Tv {
        Tv {
            code: code.to_owned(),
            signing: SigningKey::from_bytes(&random::<32>()),
            paired: Vec::new(),
            gives_its_key: true,
            key_reply: None,
            close_key_reply: false,
            proves: true,
            password: true,
            fetches: true,
            film: 600.0,
            speed: 1.0,
            leaves: false,
            refuse: None,
            lose_reply: None,
            poll: None,
            asked: Vec::new(),
            fetched: Vec::new(),
            list: String::new(),
            playing: false,
            film_at: None,
        }
    }

    /// As it would be after being reset: a new key, nobody paired.
    pub fn reset(&mut self) {
        self.signing = SigningKey::from_bytes(&random::<32>());
        self.paired.clear();
    }

    /// Its film plays, if none does yet.
    pub fn begin(&mut self) {
        self.playing = true;
        self.film_at.get_or_insert((0.0, Instant::now(), 1.0));
    }

    /// Someone there closes what plays.
    pub fn close(&mut self) {
        (self.playing, self.film_at) = (false, None);
    }

    /// Where its film is by now.
    fn at(&self) -> Option<(f64, f64)> {
        let (at, since, rate) = self.film_at?;
        Some(((at + since.elapsed().as_secs_f64() * rate * self.speed).min(self.film), rate))
    }
}

/// A receiver paired with, and what that left this side with.
pub fn paired(code: &str) -> (Arc<Mutex<Tv>>, SocketAddr, super::Credentials) {
    let tv = Arc::new(Mutex::new(Tv::new(code)));
    let at = serve(tv.clone());
    let link = super::Link::connect(at, HANG).expect("the loopback");
    let paired = super::Setup::begin(link).and_then(|s| s.finish(code)).expect("its own code");
    tv.lock().unwrap().asked.clear();
    (tv, at, paired.credentials)
}

/// The receiver on the loopback, for as long as the program runs.
pub fn serve(tv: Arc<Mutex<Tv>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port on the loopback");
    let at = listener.local_addr().expect("its address");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tv = tv.clone();
            std::thread::spawn(move || connection(stream, &tv));
        }
    });
    at
}

/// Did the sender ask to stop the film or close the connection?
pub fn asked_to_stop(stream: &mut TcpStream) -> bool {
    let deadline = Instant::now() + stream.read_timeout().unwrap().unwrap_or(HANG).min(HANG);
    let mut bytes = Vec::new();
    let mut buf = [0; 1024];
    loop {
        let left = deadline.checked_duration_since(Instant::now()).expect("waiting for /stop");
        stream.set_read_timeout(Some(left)).unwrap();
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            assert!(bytes.is_empty());
            return false;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some((line, ..)) = request(&bytes) {
            assert_eq!(line, "POST /stop HTTP/1.1");
            return true;
        }
    }
}

/// What one connection has come to in pairing and proving.
#[derive(Default)]
struct Proof {
    srp: Option<srp::Server>,
    key: Vec<u8>,
    keys: Option<Keys>,
    proved: bool,
}

/// Theirs and ours for a connection, theirs to keep, and the stream
/// their signature is under.
type Keys = ([u8; 32], [u8; 32], [u8; 32], Ctr);

fn connection(mut stream: TcpStream, tv: &Arc<Mutex<Tv>>) {
    let (mut came, mut buf, mut proof) = (Vec::new(), [0u8; 4096], Proof::default());
    loop {
        let (first, head, body, used) = loop {
            if let Some(whole) = request(&came) {
                break whole;
            }
            let Ok(n @ 1..) = stream.read(&mut buf) else { return };
            came.extend(&buf[..n]);
        };
        came.drain(..used);
        let header = |name: &str| head.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
        let mut words = first.split(' ');
        let (method, path) = (words.next().unwrap_or_default().to_owned(), words.next().unwrap_or_default().to_owned());
        if header("X-Apple-Session-ID").is_none() {
            tv.lock().unwrap().asked.push(format!("{method} {path} (no session)"));
            continue;
        }
        let mut more = String::new();
        let (status, answer) = {
            let mut tv = tv.lock().unwrap();
            let open = path.starts_with("/pair-") || path == "/play";
            let right = {
                let asks = ("airplay".to_owned(), NONCE.to_owned());
                header("Authorization") == Some(authorization(&asks, &tv.code, &method, &path).as_str())
            };
            if tv.password && !open && !right {
                more = format!("WWW-Authenticate: Digest realm=\"airplay\", nonce=\"{NONCE}\"\r\n");
                debug_assert!(asked(more.trim().strip_prefix("WWW-Authenticate: ").unwrap_or_default()).is_some());
                (401, Vec::new())
            } else {
                tv.asked.push(format!("{method} {path}"));
                if path == "/playback-info"
                    && tv.film_at.is_some()
                    && let Some(test) = tv.poll.take()
                {
                    let _ = test.send(stream);
                    return;
                }
                answer(&mut tv, &mut proof, &path, &body)
            }
        };
        let lose = tv.lock().unwrap().lose_reply == Some(path.as_str());
        // (Fetched and played from here on, while it's asked other things.)
        if path == "/play" && status == 200 && tv.lock().unwrap().fetches {
            let address = pl::read(&body).and_then(|b| pl::text(&b, &["Content-Location"]).map(str::to_owned)).unwrap_or_default();
            if lose {
                // Read the first playlist before losing the reply. The
                // test decides when the player comes for the next one.
                let list = String::from_utf8(get(&address).unwrap()).unwrap();
                let mut tv = tv.lock().unwrap();
                tv.list = list;
                tv.playing = true;
                return;
            }
            let tv = tv.clone();
            std::thread::spawn(move || play(&tv, &address));
        }
        if lose {
            return;
        }
        if path == "/pair-setup-pin" && tv.lock().unwrap().close_key_reply && pl::read(&body).is_some_and(|v| pl::at(&v, &["epk"]).is_some()) {
            let _ = stream.write_all(format!("HTTP/1.1 {status} It\r\nConnection: close\r\n\r\n").as_bytes());
            let _ = stream.write_all(&answer);
            return;
        }
        let _ = stream.write_all(format!("HTTP/1.1 {status} It\r\n{more}Content-Length: {}\r\n\r\n", answer.len()).as_bytes());
        let _ = stream.write_all(&answer);
    }
}

fn answer(tv: &mut Tv, proof: &mut Proof, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    if tv.refuse == path.split('?').next() {
        return (500, Vec::new());
    }
    let ok = |v: Value| (200, pl::write(&v));
    match path.split('?').next().unwrap_or_default() {
        "/pair-pin-start" => (200, Vec::new()),
        "/pair-setup-pin" => {
            let said = pl::read(body).unwrap_or(Value::Boolean(false));
            let data = |name: &str| said.as_dictionary().and_then(|d| d.get(name)).and_then(Value::as_data).map(<[u8]>::to_vec);
            if let Some(user) = pl::text(&said, &["user"]) {
                let server = srp::Server::new(&srp::OLDER, user, &random::<32>(), &random::<16>(), &tv.code);
                let answer = pl::dict([("pk", Value::Data(server.public.clone())), ("salt", Value::Data(server.salt.clone()))]);
                proof.srp = Some(server);
                return ok(answer);
            }
            if let (Some(srp), Some(key), Some(theirs)) = (&proof.srp, data("pk"), data("proof")) {
                let Some((key, mut ours)) = srp.check(&key, &theirs) else { return (470, Vec::new()) };
                proof.key = key;
                if !tv.proves {
                    ours[0] ^= 1;
                }
                return ok(pl::dict([("proof", Value::Data(ours))]));
            }
            let (Some(sealed), Some(tag), false) = (data("epk"), data("authTag"), proof.key.is_empty()) else { return (470, Vec::new()) };
            let (open, iv) = sealing(&proof.key, 1);
            let Some(theirs) = open.decrypt(&iv.into(), &[sealed, tag].concat()[..]).ok().and_then(|k| <[u8; 32]>::try_from(k).ok()) else { return (470, Vec::new()) };
            tv.paired.push(theirs);
            if let Some(reply) = tv.key_reply.take() {
                return (200, reply);
            }
            if !tv.gives_its_key {
                return (200, Vec::new());
            }
            let (seal, iv) = sealing(&proof.key, 2);
            let mut sealed = seal.encrypt(&iv.into(), &tv.signing.verifying_key().to_bytes()[..]).expect("sealing a key");
            let tag = sealed.split_off(32);
            ok(pl::dict([("epk", Value::Data(sealed)), ("authTag", Value::Data(tag))]))
        }
        "/pair-verify" => match body {
            [1, 0, 0, 0, rest @ ..] if rest.len() == 64 => {
                let (theirs, long): ([u8; 32], [u8; 32]) = (rest[..32].try_into().expect("32"), rest[32..].try_into().expect("32"));
                let secret = random::<32>();
                let ours = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
                let shared = MontgomeryPoint(theirs).mul_clamped(secret).to_bytes();
                let mut cipher = Ctr::new(&made("Pair-Verify-AES-Key", &shared).into(), &made("Pair-Verify-AES-IV", &shared).into());
                let mut signature = tv.signing.sign(&[ours, theirs].concat()).to_bytes();
                cipher.apply_keystream(&mut signature);
                proof.keys = Some((theirs, ours, long, cipher));
                (200, [&ours[..], &signature].concat())
            }
            [0, 0, 0, 0, rest @ ..] => {
                let (Some((theirs, ours, long, mut cipher)), Ok(mut signature)) = (proof.keys.take(), <[u8; 64]>::try_from(rest)) else { return (470, Vec::new()) };
                cipher.apply_keystream(&mut signature);
                proof.proved = tv.paired.contains(&long) && signed_by(&long, &[theirs, ours].concat(), Some(&signature));
                (if proof.proved { 200 } else { 470 }, Vec::new())
            }
            _ => (400, Vec::new()),
        },
        "/play" if proof.proved => (200, Vec::new()),
        "/play" => (403, Vec::new()),
        "/rate" => {
            let rate = path.rsplit('=').next().and_then(|r| r.parse().ok()).unwrap_or(0.0);
            tv.film_at = tv.at().map(|(at, _)| (at, Instant::now(), rate));
            (200, Vec::new())
        }
        "/scrub" => {
            let to = path.rsplit('=').next().and_then(|r| r.parse().ok()).unwrap_or(0.0);
            tv.film_at = tv.at().map(|(_, rate)| (to, Instant::now(), rate));
            (200, Vec::new())
        }
        // (To the end of a film. What's live has none, and goes on.)
        "/stop" => {
            if tv.film_at.take().is_some() {
                tv.playing = false;
            }
            (200, Vec::new())
        }
        "/playback-info" => match tv.at() {
            Some((at, rate)) => ok(pl::dict([("position", Value::from(at)), ("duration", Value::from(tv.film)), ("rate", Value::from(rate)), ("readyToPlay", Value::from(true))])),
            None => ok(pl::dict([("position", Value::from(0.0)), ("duration", Value::from(0.0)), ("rate", Value::from(0.0)), ("readyToPlay", Value::from(false))])),
        },
        _ => (404, Vec::new()),
    }
}

/// What's at an address, whole.
pub(super) fn get(address: &str) -> Option<Vec<u8>> {
    let (host, path) = address.strip_prefix("http://")?.split_once('/')?;
    let mut stream = TcpStream::connect(host).ok()?;
    stream.set_read_timeout(Some(HANG)).ok()?;
    stream.write_all(format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut all = Vec::new();
    stream.read_to_end(&mut all).ok()?;
    let end = all.windows(4).position(|w| w == b"\r\n\r\n")?;
    all.starts_with(b"HTTP/1.1 200").then(|| all[end + 4..].to_vec())
}

pub(super) fn play(tv: &Mutex<Tv>, address: &str) {
    tv.lock().unwrap().playing = true;
    if !address.ends_with(".m3u8") {
        let Some(film) = get(address) else { return };
        let mut tv = tv.lock().unwrap();
        tv.fetched.push((address.rsplit('/').next().unwrap_or_default().to_owned(), film));
        tv.film_at = Some((0.0, Instant::now(), 1.0));
        return;
    }
    let folder = address.rsplit_once('/').map_or("", |(folder, _)| folder);
    loop {
        if tv.lock().unwrap().leaves {
            tv.lock().unwrap().playing = false;
            return;
        }
        let Some(list) = get(address).and_then(|l| String::from_utf8(l).ok()) else { return };
        for name in list.lines().filter(|l| !l.starts_with('#')) {
            if !tv.lock().unwrap().fetched.iter().any(|(n, _)| n == name)
                && let Some(bytes) = get(&format!("{folder}/{name}"))
            {
                tv.lock().unwrap().fetched.push((name.to_owned(), bytes));
            }
        }
        let ended = list.contains("#EXT-X-ENDLIST");
        tv.lock().unwrap().list = list;
        if ended {
            tv.lock().unwrap().playing = false;
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
