//! A Cast receiver of a test's own, on the loopback: it takes TLS
//! connections with a certificate it signed itself, runs the app it's
//! asked to, and, as a real one, hears only who has connected to who
//! they speak to. Asked to play a film, it fetches it (a part, then the
//! whole) and "plays" it for as long as it's told to; offered a screen,
//! it takes its streams ([`streams`]). It shows nothing: it keeps what it
//! was asked and what came, for the test to look at.

#[cfg(feature = "show")]
pub mod streams;

use std::{
    collections::HashSet,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{Value, json};

use super::{
    PLAYER,
    channel::{CONNECTION, HEARTBEAT, RECEIVER, RECEIVERS, Tls, feed, plain},
    message::Message,
    play::MEDIA,
};
use crate::pairing::hap::random;

/// What ends a test that's broken, and nothing else: none is judged by
/// how long it takes.
pub const HANG: Duration = Duration::from_secs(75);

/// Wait until it `is` so.
pub fn until(what: &str, mut is: impl FnMut() -> bool) {
    let began = Instant::now();
    while !is() {
        assert!(began.elapsed() < HANG, "never: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Default)]
pub struct Now {
    /// The app it runs: which, its session, its name.
    app: Option<(String, String, String)>,
    /// Everyone connected: its status is told to all of them.
    everyone: Vec<Says>,
}

pub struct Tv {
    /// How long its film plays for before it ends (it says the film is
    /// ten minutes long, and ends when it's told to here).
    pub film: Duration,
    /// It fetches the film (one that doesn't never plays).
    pub fetches: bool,
    /// It refuses the film.
    pub refuses: bool,
    /// Another sender's film is asked for while it takes this one.
    pub cancels: bool,
    /// Another sender's app runs on it, and whoever asks for the same is
    /// given that one; what it's offered goes to the other, unanswered.
    pub busy: bool,
    /// It asks whoever is in front of it before it starts an app, and
    /// they say no.
    pub declines: bool,
    /// What it says is in its player at the film's end, one status after
    /// another, in place of the film played through.
    pub ends: Vec<Value>,
    /// Another sender takes it over once the film plays.
    pub leaves: bool,
    /// It has no such app (a speaker, asked to show a screen).
    pub without: Option<String>,
    /// Why it won't start that one, as it says it.
    pub why: String,
    /// What it was asked, in order.
    pub asked: Vec<String>,
    /// The film as it was told of it: LOAD, whole.
    pub load: Value,
    /// What it fetched: the whole, bytes 10 to 19 asked for by
    /// themselves, and what it was served as.
    pub fetched: Vec<u8>,
    pub part: Vec<u8>,
    pub kind: String,
    /// Its volume, and whether it's muted.
    pub volume: (f64, bool),
    /// How it is now, its own to keep.
    pub now: Now,
    /// What an offered screen is answered with, besides the port, and
    /// what was shown.
    pub takes: Value,
    #[cfg(feature = "show")]
    pub shown: Arc<Mutex<streams::Shown>>,
}

impl Default for Tv {
    fn default() -> Tv {
        Tv {
            film: Duration::from_millis(300),
            fetches: true,
            refuses: false,
            cancels: false,
            busy: false,
            declines: false,
            ends: Vec::new(),
            leaves: false,
            without: None,
            why: "NOT_FOUND".into(),
            asked: Vec::new(),
            load: Value::Null,
            fetched: Vec::new(),
            part: Vec::new(),
            kind: String::new(),
            volume: (0.4, false),
            now: Now::default(),
            takes: json!({
                "constraints": { "video": { "maxDimensions": { "width": 1920, "height": 1080, "frameRate": "30" }, "maxBitRate": 8_000_000 } },
                "display": { "dimensions": { "width": 1920, "height": 1080, "frameRate": "60" }, "aspectRatio": "16:9", "scaling": "sender" },
            }),
            #[cfg(feature = "show")]
            shown: Arc::default(),
        }
    }
}

impl Tv {
    fn status(&self) -> Value {
        let apps: Vec<Value> = self
            .now
            .app
            .iter()
            .map(|(id, session, name)| json!({ "appId": id, "displayName": "A test's", "isIdleScreen": false, "sessionId": session, "transportId": name, "statusText": "", "namespaces": [{ "name": MEDIA }] }))
            .collect();
        json!({ "type": "RECEIVER_STATUS", "status": { "applications": apps, "isActiveInput": true, "volume": { "controlType": "attenuation", "level": self.volume.0, "muted": self.volume.1, "stepInterval": 0.05 } } })
    }
}

impl Tv {
    fn tell_everyone(&self) {
        let status = self.status();
        self.now.everyone.iter().for_each(|s| s.say(RECEIVER, RECEIVERS, &status));
    }
}

/// What it was asked, once the sender has said goodbye: read as soon as
/// the sender is done, its last words may not have come yet. The list
/// starts again from there.
pub fn asked(tv: &Mutex<Tv>) -> Vec<String> {
    let began = Instant::now();
    while tv.lock().unwrap().asked.last().is_none_or(|a| a != "CLOSE") && began.elapsed() < HANG {
        std::thread::sleep(Duration::from_millis(2));
    }
    std::mem::take(&mut tv.lock().unwrap().asked)
}

/// A certificate signed by itself (Ed25519), as X.509 writes one, and its
/// key.
fn certificate() -> (Vec<u8>, Vec<u8>) {
    fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        let mut out = vec![tag];
        match body.len() {
            n @ 0..128 => out.push(n as u8),
            n @ 128..256 => out.extend([0x81, n as u8]),
            n => out.extend([0x82, (n >> 8) as u8, n as u8]),
        }
        out.extend(body);
        out
    }
    let seed = random::<32>();
    let key = SigningKey::from_bytes(&seed);
    let ed25519 = der(0x30, &[&[6, 3, 0x2b, 0x65, 0x70]]);
    let name = der(0x30, &[&der(0x31, &[&der(0x30, &[&[6, 3, 0x55, 4, 3], &der(0x0c, &[b"A receiver of a test's own"])])])]);
    let bits = |b: &[u8]| der(3, &[&[0], b]);
    let to_sign = der(
        0x30,
        &[
            &[0xa0, 3, 2, 1, 2],
            &[2, 1, 1],
            &ed25519,
            &name,
            &der(0x30, &[&der(0x17, &[b"200101000000Z"]), &der(0x17, &[b"491231235959Z"])]),
            &name,
            &der(0x30, &[&ed25519, &bits(key.verifying_key().as_bytes())]),
        ],
    );
    let signed = der(0x30, &[&to_sign, &ed25519, &bits(&key.sign(&to_sign).to_bytes())]);
    (signed, der(0x30, &[&[2, 1, 0], &ed25519, &der(4, &[&der(4, &[&seed])])]))
}

/// How it takes a connection: with a certificate of its own.
pub(super) fn config() -> Arc<rustls::ServerConfig> {
    let (cert, key) = certificate();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(olo_pqc::tls::provider()))
        .with_safe_default_protocol_versions()
        .expect("TLS's versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], rustls::pki_types::PrivatePkcs8KeyDer::from(key).into())
        .expect("a certificate of its own");
    Arc::new(config)
}

/// The receiver on the loopback at one address for as long as the
/// program runs, one connection after another (and several at once).
pub fn serve(tv: Arc<Mutex<Tv>>) -> SocketAddr {
    let config = config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port on the loopback");
    let at = listener.local_addr().expect("its address");
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let (tv, config) = (tv.clone(), config.clone());
            std::thread::spawn(move || {
                let _ = connection(tcp, &config, tv);
            });
        }
    });
    at
}

/// The receiver's way to say something on a connection, from any thread.
#[derive(Clone)]
struct Says(Arc<Mutex<Tls>>);

impl Says {
    fn say(&self, from: &str, namespace: &str, what: &Value) {
        // (To everyone connected, as statuses are.)
        let m = Message { from: from.into(), to: "*".into(), namespace: namespace.into(), text: what.to_string() };
        let _ = self.0.lock().unwrap().say(&m.write());
    }
}

/// The film's status: ours is its seventh.
fn film(state: &str, more: Value) -> Value {
    let mut s = json!({ "mediaSessionId": 7, "playerState": state, "playbackRate": 1, "currentTime": 0.0 });
    if let (Value::Object(s), Value::Object(more)) = (&mut s, more) {
        s.extend(more);
    }
    json!({ "type": "MEDIA_STATUS", "requestId": 0, "status": [s] })
}

/// One connection to it, to its end.
pub(super) fn connection(mut tcp: TcpStream, config: &Arc<rustls::ServerConfig>, tv: Arc<Mutex<Tv>>) -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = rustls::Connection::from(rustls::ServerConnection::new(config.clone())?);
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    let says = Says(Arc::new(Mutex::new(Tls { conn, tcp: tcp.try_clone()? })));
    tv.lock().unwrap().now.everyone.push(says.clone());
    let mut heard = HashSet::new();
    // (What takes the screens shown on it: gone when the connection is.)
    #[cfg(feature = "show")]
    let mut screens = Vec::new();
    let (mut came, mut began) = (Vec::new(), None::<Instant>);
    loop {
        plain(&mut says.0.lock().unwrap().conn, &mut came)?;
        while let Some(m) = Message::next(&mut came)? {
            let said: Value = serde_json::from_str(&m.text)?;
            let kind = said["type"].as_str().unwrap_or_default().to_owned();
            let ask = |what: String| tv.lock().unwrap().asked.push(what);
            let answer = |from: &str, mut what: Value| {
                what["requestId"] = said["requestId"].clone();
                says.say(from, &m.namespace, &what);
            };
            match (m.namespace.as_str(), kind.as_str()) {
                (CONNECTION, "CONNECT") => {
                    heard.insert(m.to.clone());
                }
                (CONNECTION, "CLOSE") => {
                    ask("CLOSE".into());
                    heard.remove(&m.to);
                }
                // (No one it knows: nothing is said to that.)
                _ if !heard.contains(&m.to) => ask(format!("{kind} unconnected")),
                (HEARTBEAT, "PING") => says.say(&m.to, HEARTBEAT, &json!({ "type": "PONG" })),
                (HEARTBEAT, _) => ask(kind),
                (RECEIVERS, "GET_STATUS") => {
                    let tv = tv.lock().unwrap();
                    if tv.busy {
                        // (Both of its apps, whichever is asked for next.)
                        let theirs = |id: &str| json!({ "appId": id, "sessionId": "session-theirs", "transportId": "app-theirs" });
                        let mut status = tv.status();
                        status["status"]["applications"] = json!([theirs(PLAYER), theirs("0F5096E8")]);
                        answer(RECEIVER, status);
                    } else {
                        answer(RECEIVER, tv.status());
                    }
                }
                (RECEIVERS, "LAUNCH") => {
                    let id = said["appId"].as_str().unwrap_or_default().to_owned();
                    ask(format!("LAUNCH {id}"));
                    let mut tv = tv.lock().unwrap();
                    if tv.without.as_deref() == Some(&id) {
                        answer(RECEIVER, json!({ "type": "LAUNCH_ERROR", "reason": tv.why }));
                        continue;
                    }
                    if tv.busy {
                        tv.now.app = Some((id, "session-theirs".into(), "app-theirs".into()));
                        answer(RECEIVER, tv.status());
                        continue;
                    }
                    // (A television says first that it's asking whoever
                    // is there, and has the app only in a later status.)
                    answer(RECEIVER, json!({ "type": "LAUNCH_STATUS", "status": "USER_PENDING_AUTHORIZATION" }));
                    if tv.declines {
                        answer(RECEIVER, json!({ "type": "LAUNCH_ERROR", "reason": "CANCELLED" }));
                        continue;
                    }
                    let hex: String = random::<8>().iter().map(|b| format!("{b:02x}")).collect();
                    tv.now.app = Some((id, format!("session-{hex}"), format!("app-{hex}")));
                    tv.tell_everyone();
                }
                (RECEIVERS, "STOP") => {
                    let mut tv = tv.lock().unwrap();
                    let ours = tv.now.app.as_ref().is_some_and(|a| said["sessionId"].as_str() == Some(&a.1));
                    tv.asked.push(if ours { "STOP".into() } else { "STOP another's".into() });
                    if ours {
                        tv.now.app = None;
                    }
                    answer(RECEIVER, tv.status());
                }
                (RECEIVERS, "SET_VOLUME") => {
                    let mut tv = tv.lock().unwrap();
                    let v = &said["volume"];
                    tv.volume = (v["level"].as_f64().unwrap_or(tv.volume.0), v["muted"].as_bool().unwrap_or(tv.volume.1));
                    tv.asked.push(format!("SET_VOLUME {v}"));
                    answer(RECEIVER, tv.status());
                }
                (MEDIA, "LOAD") => {
                    ask("LOAD".into());
                    let (fetches, refuses, leaves) = {
                        let mut tv = tv.lock().unwrap();
                        tv.load = said.clone();
                        (tv.fetches, tv.refuses, tv.leaves)
                    };
                    if tv.lock().unwrap().cancels {
                        answer(&m.to, json!({ "type": "LOAD_CANCELLED" }));
                        continue;
                    }
                    // (It looks at it first.)
                    if refuses && fetches {
                        let _ = said["media"]["contentId"].as_str().and_then(crate::play::fake::fetch);
                    }
                    if refuses || said["sessionId"].as_str() != tv.lock().unwrap().now.app.as_ref().filter(|a| a.0 == PLAYER).map(|a| a.1.as_str()) {
                        answer(&m.to, json!({ "type": "LOAD_FAILED" }));
                        continue;
                    }
                    // (Another's film, before: said too.)
                    says.say(&m.to, MEDIA, &json!({ "type": "MEDIA_STATUS", "requestId": 0, "status": [{ "mediaSessionId": 6, "playerState": "IDLE", "idleReason": "INTERRUPTED" }] }));
                    answer(&m.to, film("IDLE", json!({ "extendedStatus": { "playerState": "LOADING" } })));
                    if !fetches {
                        for status in &tv.lock().unwrap().ends {
                            says.say(&m.to, MEDIA, &json!({ "type": "MEDIA_STATUS", "requestId": 0, "status": status }));
                        }
                        continue;
                    }
                    if let Some((whole, part, kind)) = said["media"]["contentId"].as_str().and_then(crate::play::fake::fetch) {
                        let mut tv = tv.lock().unwrap();
                        (tv.fetched, tv.part, tv.kind) = (whole, part, kind);
                    }
                    let from = said["currentTime"].as_f64().unwrap_or(-1.0);
                    says.say(&m.to, MEDIA, &film("BUFFERING", json!({ "currentTime": from })));
                    says.say(&m.to, MEDIA, &film("PLAYING", json!({ "currentTime": from, "media": { "duration": 600.0 } })));
                    let now = Instant::now();
                    began = Some(now);
                    let (says, tv, name) = (says.clone(), tv.clone(), m.to.clone());
                    std::thread::spawn(move || {
                        while !leaves && now.elapsed() < tv.lock().unwrap().film {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        // (Kept till it has said all of it: what it's
                        // asked meanwhile is answered after that.)
                        let mut tv = tv.lock().unwrap();
                        if leaves {
                            tv.now.app = Some(("YouTube".into(), "another".into(), "another".into()));
                            tv.tell_everyone();
                        } else if tv.ends.is_empty() {
                            says.say(&name, MEDIA, &film("IDLE", json!({ "idleReason": "FINISHED" })));
                        }
                        for status in &tv.ends {
                            says.say(&name, MEDIA, &json!({ "type": "MEDIA_STATUS", "requestId": 0, "status": status }));
                        }
                    });
                }
                (MEDIA, "STOP") => {
                    ask(format!("STOP {}", said["mediaSessionId"]));
                    answer(&m.to, film("IDLE", json!({ "idleReason": "CANCELLED" })));
                }
                (MEDIA, "PAUSE" | "PLAY") => {
                    ask(format!("{kind} {}", said["mediaSessionId"]));
                    let at = tv.lock().unwrap().load["currentTime"].as_f64().unwrap_or(0.0) + began.map_or(0.0, |b| b.elapsed().as_secs_f64());
                    answer(&m.to, film(if kind == "PAUSE" { "PAUSED" } else { "PLAYING" }, json!({ "currentTime": at })));
                }
                #[cfg(feature = "show")]
                ("urn:x-cast:com.google.cast.webrtc", "OFFER") => {
                    ask("OFFER".into());
                    if tv.lock().unwrap().busy {
                        continue;
                    }
                    let (mut takes, shown) = {
                        let tv = tv.lock().unwrap();
                        (tv.takes.clone(), tv.shown.clone())
                    };
                    let mut reply = json!({ "type": "ANSWER", "seqNum": said["seqNum"], "result": "error", "error": { "code": 1, "description": "nothing here is taken" } });
                    if takes.is_object()
                        && let Some((port, indexes, sources, taker)) = streams::take(&said["offer"], shown)
                    {
                        screens.push(taker);
                        (takes["udpPort"], takes["sendIndexes"], takes["ssrcs"]) = (json!(port), json!(indexes), json!(sources));
                        reply = json!({ "type": "ANSWER", "seqNum": said["seqNum"], "result": "ok", "answer": takes });
                    }
                    // (Some have this field too, with nothing in it.)
                    reply["requestId"] = json!(0);
                    says.say(&m.to, &m.namespace, &reply);
                }
                _ => ask(format!("{kind} unknown")),
            }
        }
        let mut buf = [0u8; 4096];
        let n = std::io::Read::read(&mut tcp, &mut buf)?;
        if n == 0 {
            let _ = tcp.shutdown(Shutdown::Both);
            return Ok(());
        }
        let mut tls = says.0.lock().unwrap();
        if !feed(&mut tls.conn, &buf[..n], &mut came)? {
            return Ok(());
        }
    }
}
