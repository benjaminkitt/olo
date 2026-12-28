//! A test's receiver's side of a screen shown on it: the packets of both
//! streams put together into frames, asked for again where they're
//! missing (some are lost on purpose), deciphered with the keys of the
//! offer, and kept for the test.

use std::{
    collections::BTreeMap,
    net::UdpSocket,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::cast::{rtcp, rtp, rtp::Keys};

/// What a shown screen sent.
#[derive(Debug, Default)]
pub struct Shown {
    /// Each picture: a key frame, its time on its clock (90 000 a
    /// second), and what it is (Annex B).
    pub pictures: Vec<(bool, u32, Vec<u8>)>,
    /// Each packet of sound: its time (48 000 a second), and its Opus.
    pub sounds: Vec<(u32, Vec<u8>)>,
    /// Each stream's clock as last reported: the day's time (NTP's), and
    /// what it is on the stream's.
    pub clocks: BTreeMap<u32, (u64, u32)>,
    /// Packets that came, those lost on purpose, and those that came
    /// though they were there already.
    pub packets: usize,
    pub lost: usize,
    pub twice: usize,
    /// One packet in so many is lost (0: none).
    pub loses: usize,
    /// It's to say once that it lost its picture.
    pub wants_key: bool,
    /// It's to go silent.
    pub silent: bool,
    /// So many of each stream's reports are lost before one gets there.
    pub loses_reports: usize,
    /// How much later than it might it answers.
    pub slow: Duration,
}

/// A frame on its way in.
struct Coming {
    key: bool,
    time: u32,
    pieces: Vec<Option<Vec<u8>>>,
}

struct Lane {
    source: u32,
    ours: u32,
    kind: u8,
    keys: Keys,
    picture: bool,
    /// Every frame up to this one has been given out.
    through: i64,
    /// Those after it, as far as they're here.
    frames: BTreeMap<i64, Coming>,
    report: Option<(u32, Instant)>,
    /// Its reports so far, those lost with them.
    reports: usize,
}

fn keys(stream: &Value) -> Option<Keys> {
    let hex = |k: &str| -> Option<[u8; 16]> {
        let s = stream[k].as_str().filter(|s| s.len() == 32)?;
        let bytes: Option<Vec<u8>> = (0..16).map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()).collect();
        bytes?.try_into().ok()
    };
    Some(Keys { key: hex("aesKey")?, mask: hex("aesIvMask")? })
}

/// What takes a screen's packets, on a thread of its own till this is
/// dropped.
pub(super) struct Taker(Arc<AtomicBool>);

impl Drop for Taker {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

/// Takes the H.264 and the Opus of an offer: the port they go to, their
/// indexes, the sources its own packets name, and what takes them.
pub(super) fn take(offer: &Value, shown: Arc<Mutex<Shown>>) -> Option<(u16, Vec<u64>, Vec<u32>, Taker)> {
    let mut lanes = Vec::new();
    let mut indexes = Vec::new();
    for s in offer["supportedStreams"].as_array()? {
        let picture = match (s["codecName"].as_str(), s["timeBase"].as_str()) {
            (Some("h264"), Some("1/90000")) => true,
            (Some("opus"), Some("1/48000")) => false,
            _ => continue,
        };
        let source = s["ssrc"].as_u64()? as u32;
        lanes.push(Lane { source, ours: source + 1, kind: s["rtpPayloadType"].as_u64()? as u8, keys: keys(s)?, picture, through: -1, frames: BTreeMap::new(), report: None, reports: 0 });
        indexes.push(s["index"].as_u64()?);
    }
    let socket = UdpSocket::bind("127.0.0.1:0").ok()?;
    let port = socket.local_addr().ok()?.port();
    let sources = lanes.iter().map(|l| l.ours).collect();
    let over = Arc::new(AtomicBool::new(false));
    let taker = Taker(over.clone());
    std::thread::spawn(move || run(&socket, lanes, &shown, &over));
    Some((port, indexes, sources, taker))
}

fn run(socket: &UdpSocket, mut lanes: Vec<Lane>, shown: &Mutex<Shown>, over: &AtomicBool) {
    let _ = socket.set_read_timeout(Some(Duration::from_millis(10)));
    let mut buf = [0u8; 2048];
    let (began, mut sender, mut said) = (Instant::now(), None, Instant::now());
    while !over.load(Relaxed) {
        let mut done = false;
        if let Ok((n, from)) = socket.recv_from(&mut buf) {
            sender = Some(from);
            done = came(&buf[..n], &mut lanes, &mut shown.lock().unwrap());
        }
        // Said when a frame is whole, and now and again.
        let (Some(to), true) = (sender, done || said.elapsed() >= Duration::from_millis(10)) else { continue };
        said = Instant::now();
        let (lost, slow) = {
            let mut s = shown.lock().unwrap();
            if s.silent {
                continue;
            }
            (std::mem::take(&mut s.wants_key), s.slow)
        };
        std::thread::sleep(slow);
        for l in &lanes {
            let newest = l.frames.last_key_value().map_or(l.through, |(id, _)| *id);
            let mut missing = Vec::new();
            for id in l.through + 1..=newest {
                match l.frames.get(&id) {
                    None => missing.push((id as u8, rtcp::WHOLE)),
                    Some(f) => missing.extend(f.pieces.iter().enumerate().filter(|(_, p)| p.is_none()).map(|(n, _)| (id as u8, n as u16))),
                }
            }
            missing.truncate(200);
            let heard = l.report.map(|(report, at)| (report, (at.elapsed().as_secs_f64() * 65_536.0) as u32));
            let when = (began.elapsed().as_nanos() * (1 << 32) / 1_000_000_000) as u64;
            let _ = socket.send_to(&rtcp::said(l.ours, l.source, heard, when, l.through as u8, &missing, lost && l.picture), to);
        }
    }
}

/// A packet taken; true if a frame is whole by it.
fn came(bytes: &[u8], lanes: &mut [Lane], shown: &mut Shown) -> bool {
    if rtcp::is(bytes) {
        // A report: its source, the time, and the stream's.
        let four = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().expect("four bytes")));
        if let (200, Some(source), Some(high), Some(low), Some(time)) = (bytes[1], four(4), four(8), four(12), four(16))
            && let Some(l) = lanes.iter_mut().find(|l| l.source == source)
        {
            l.reports += 1;
            if l.reports <= shown.loses_reports {
                return false;
            }
            l.report = Some((high << 16 | low >> 16, Instant::now()));
            shown.clocks.insert(source, (u64::from(high) << 32 | u64::from(low), time));
        }
        return false;
    }
    let Some(p) = rtp::read(bytes) else { return false };
    let Some(l) = lanes.iter_mut().find(|l| l.source == p.source && l.kind == p.kind) else { return false };
    // (As Google's own receiver: until it knows the stream's clock, it
    // can't say when a frame is to be shown, and takes no frame's start.)
    if l.report.is_none() && p.n == 0 {
        return false;
    }
    shown.packets += 1;
    if shown.loses > 0 && shown.packets.is_multiple_of(shown.loses) {
        shown.lost += 1;
        return false;
    }
    let after = (i64::from(p.frame) - l.through - 1) & 0xff;
    // (Behind: given out already.)
    if after > 127 {
        shown.twice += 1;
        return false;
    }
    let Coming { pieces, .. } = l.frames.entry(l.through + 1 + after).or_insert_with(|| Coming { key: p.key, time: p.time, pieces: vec![None; usize::from(p.last) + 1] });
    let Some(piece) = pieces.get_mut(usize::from(p.n)) else { return false };
    if piece.replace(p.piece.to_vec()).is_some() {
        shown.twice += 1;
        return false;
    }
    let whole = pieces.iter().all(Option::is_some);
    while l.frames.first_key_value().is_some_and(|(id, f)| *id == l.through + 1 && f.pieces.iter().all(Option::is_some)) {
        let Some((id, Coming { key, time, pieces })) = l.frames.pop_first() else { break };
        let mut data: Vec<u8> = pieces.into_iter().flatten().flatten().collect();
        l.keys.apply(id as u32, &mut data);
        l.through = id;
        if l.picture {
            shown.pictures.push((key, time, data));
        } else {
            shown.sounds.push((time, data));
        }
    }
    whole
}
