//! A screen shown live on an older receiver, as a film that's still being
//! made (HTTP Live Streaming, RFC 8216): the encoder's pictures and the
//! computer's sound go into segments of a second ([`super::ts`]), kept in
//! memory and served from here; the receiver is given the address of the
//! list of them, fetches it again every second and plays what's new.
//!
//! It's seconds behind: a player begins three segments from the end, and
//! a segment is whole before it's listed. Good for a film or a talk, too
//! late to work by.
//!
//! **Stopping it is this side's to do.** `POST /stop` sends AirScreen to
//! the end of a film, and what's live has none, so it goes on playing. So
//! the list is ended first, and that said once the receiver has it.

use std::{
    collections::VecDeque,
    io::Write as _,
    net::{SocketAddr, TcpStream},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use olo_video::aac::{self, Aac};

use super::{
    Credentials, Link,
    play::{NEVER_CAME, ask_to_play},
    ts::{self, TICKS},
};
use crate::{
    mirror::{End, Options, Screen, Shows, decibels, video},
    pairing::Closer,
    play::{
        Error, Trace,
        serve::{Asked, Gives, Served, plain},
    },
};

/// Request a key frame after a second. Accept one up to 100 ms early.
const SEGMENT: Duration = Duration::from_secs(1);
/// Fixed playlist target duration in whole seconds.
const LONGEST: u64 = 2;
/// Start playback after three segments. Keep at least six on the list.
const FIRST: usize = 3;
const LISTED: usize = 6;
/// Budget for completed segments, including any still being sent.
/// The count also bounds bookkeeping if the encoder outruns playback.
const STORAGE: usize = 64 * 1024 * 1024;
const MAX_SEGMENTS: usize = 64;
/// How far behind that comes to, about.
const LEAD: Duration = Duration::from_secs(4);
/// A picture that hasn't changed is sent again this often: a segment has
/// to come of a still screen too.
const AGAIN: Duration = Duration::from_millis(250);
/// The receiver has gone when it hasn't come for the list this long.
const GONE: Duration = Duration::from_secs(12);
/// How long it has to begin, and to learn that the list has ended.
const BEGINS: Duration = Duration::from_secs(20);
const LEARNS: Duration = Duration::from_secs(3);

/// What every receiver from before AirPlay 2 decodes.
const LARGEST: (u32, u32) = (1920, 1080);
const FASTEST: u32 = 30;
const BITS: u32 = 8_000_000;

const RATE: u32 = 48_000;
/// An AAC frame's length in ticks.
const FRAME: u64 = aac::FRAME as u64 * TICKS / RATE as u64;
/// Sound this far from where it should be wasn't captured for a while.
const GAP: u64 = TICKS / 10;

const LIST: &str = "screen.m3u8";

struct Segment {
    number: u64,
    duration: Duration,
    longest_list: Duration,
    expires: Option<Instant>,
    bytes: Arc<Vec<u8>>,
}

/// What the receiver fetches.
#[derive(Default)]
struct Listed {
    segments: VecDeque<Segment>,
    next: u64,
    /// When the list changed and the first number it does not yet show.
    published: Option<(Instant, u64)>,
    /// Nothing more comes, and the receiver has been told so.
    ended: bool,
    told: bool,
    /// The worker has sent /play and is waiting for its answer.
    requesting: bool,
    /// When the receiver last fetched the list with GET.
    came: Option<Instant>,
    /// Why the showing is over, once it is.
    over: Option<End>,
    /// This side is stopping it.
    stopping: bool,
}

impl Listed {
    // The first GET starts playback. Silence before that is a failure,
    // while silence after it means the receiver stopped watching.
    fn wait_for_get(&self, begun: Instant, now: Instant, gone: Duration) -> Result<Duration, End> {
        let until = self.came.map_or(begun + BEGINS, |last| last + gone);
        if now < until {
            Ok(until - now)
        } else if self.came.is_none() {
            Err(End::Failed(NEVER_CAME.into()))
        } else {
            Err(End::Stopped("it was stopped at the receiver".into()))
        }
    }

    fn add_at(&mut self, seconds: f64, bytes: Vec<u8>, now: Instant) -> Result<(), String> {
        // Count buffers held by a reader even after their deadline.
        self.segments.retain(|s| s.expires.is_none_or(|end| now < end) || Arc::strong_count(&s.bytes) > 1);
        let used: usize = self.segments.iter().map(|s| s.bytes.capacity()).sum();
        if self.segments.len() >= MAX_SEGMENTS || bytes.capacity() > STORAGE - used {
            return Err("the live stream reached its storage limit".into());
        }
        let duration = Duration::from_secs_f64(seconds);
        self.segments.push_back(Segment { number: self.next, duration, longest_list: Duration::ZERO, expires: None, bytes: Arc::new(bytes) });
        self.next += 1;
        self.publish_at(now);
        Ok(())
    }

    fn publish_at(&mut self, now: Instant) {
        // RFC 8216 section 6.2.1. A new live list waits at least half
        // the target duration. Capture timestamps can run ahead of
        // publication when the encoder catches up. ENDLIST is final.
        if let Some((last, next)) = self.published {
            if next == self.next || (!self.ended && now.saturating_duration_since(last) < Duration::from_secs(LONGEST) / 2) {
                return;
            }
        } else if self.segments.len() < FIRST && !self.ended {
            return;
        }
        // Every completed segment must appear in at least one list,
        // even when a burst spans more than the usual six entries.
        let pending = self.next - self.published.map_or(0, |(_, next)| next);
        self.published = Some((now, self.next));

        // RFC 8216 section 6.2.2. Removing the oldest entry must leave three
        // target durations. A reader of any earlier list still has time
        // to fetch that entry for its duration plus the longest such list.
        let mut span = Duration::ZERO;
        let mut count = 0;
        for s in self.segments.iter().rev().take_while(|s| s.expires.is_none()) {
            span += s.duration;
            count += 1;
            if count >= LISTED && count as u64 >= pending && span >= Duration::from_secs(3 * LONGEST) {
                break;
            }
        }
        for (n, s) in self.segments.iter_mut().rev().take_while(|s| s.expires.is_none()).enumerate() {
            if n < count {
                s.longest_list = s.longest_list.max(span);
            } else {
                s.expires = Some(now + s.longest_list + s.duration);
            }
        }
    }

    fn text_at(&mut self, now: Instant) -> String {
        self.publish_at(now);
        let next = self.published.map_or(0, |(_, next)| next);
        let listed = self.segments.iter().filter(|s| s.expires.is_none() && s.number < next);
        let first = listed.clone().next().map_or(0, |s| s.number);
        let mut out = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{LONGEST}\n#EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-INDEPENDENT-SEGMENTS\n");
        for s in listed {
            out.push_str(&format!("#EXTINF:{:.3},\n{}.ts\n", s.duration.as_secs_f64(), s.number));
        }
        if self.ended {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }
}

struct Shared {
    listed: Mutex<Listed>,
    changed: Condvar,
    trace: Option<Trace>,
    on_end: Option<Arc<dyn Fn() + Send + Sync>>,
    /// [`GONE`], unless a test is in more of a hurry.
    gone: Duration,
}

impl Shared {
    fn say(&self, text: impl FnOnce() -> String) {
        if let Some(trace) = &self.trace {
            trace(&text());
        }
    }

    /// It's over, for this reason (the first said is kept).
    fn end(&self, why: End) {
        let mut listed = self.listed.lock().unwrap();
        if listed.over.is_some() || listed.stopping {
            return;
        }
        listed.over = Some(why.clone());
        drop(listed);
        self.changed.notify_all();
        self.say(|| format!("ended: {}", why.message()));
        if let Some(f) = &self.on_end {
            f();
        }
    }
}

impl Gives for Shared {
    fn give(&self, stream: &mut TcpStream, asked: &Asked) -> std::io::Result<u64> {
        if asked.method != "GET" && asked.method != "HEAD" {
            return plain(stream, "405 Method Not Allowed", "Allow: GET, HEAD\r\n");
        }
        let mut listed = self.listed.lock().unwrap();
        let ends = listed.ended;
        let (kind, bytes) = if asked.name == LIST {
            ("application/vnd.apple.mpegurl", Arc::new(listed.text_at(Instant::now()).into_bytes()))
        } else {
            let number = asked.name.strip_suffix(".ts").and_then(|n| n.parse::<u64>().ok());
            let Some(segment) = listed.segments.iter().find(|s| Some(s.number) == number) else {
                drop(listed);
                return plain(stream, "404 Not Found", "");
            };
            ("video/mp2t", segment.bytes.clone())
        };
        drop(listed);
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n", bytes.len()).as_bytes())?;
        if asked.method == "HEAD" {
            return Ok(0);
        }
        stream.write_all(&bytes)?;
        if asked.name == LIST {
            let mut listed = self.listed.lock().unwrap();
            let first = listed.came.replace(Instant::now()).is_none();
            listed.told |= ends;
            if first || ends {
                self.changed.notify_all();
            }
        }
        Ok(bytes.len() as u64)
    }
}

/// The sound on its way to a segment.
struct Voice {
    encoder: Aac,
    /// When the next frame's first sample is heard, in ticks; None: none
    /// has come.
    next: Option<u64>,
    /// Samples (both channels') short of a frame.
    rest: Vec<i16>,
}

impl Voice {
    /// `samples`, first heard `at`, into `out`: silence where some are
    /// missing, those that come late left out.
    fn put(&mut self, mut samples: &[i16], at: u64, out: &mut ts::Stream) -> Result<(), String> {
        self.next.get_or_insert(at);
        let next = self.reaches();
        if at > next + GAP {
            self.quiet(at, out)?;
        } else if at + GAP < next {
            let late = (next - at) * u64::from(RATE) / TICKS;
            samples = samples.get(late as usize * 2..).unwrap_or_default();
        }
        self.frames(samples, out)
    }

    /// When what comes next is heard: after what's short of a frame.
    fn reaches(&self) -> u64 {
        self.next.unwrap_or(0) + self.rest.len() as u64 / 2 * TICKS / u64::from(RATE)
    }

    /// Silence up to `at`.
    fn quiet(&mut self, at: u64, out: &mut ts::Stream) -> Result<(), String> {
        let mut short = at.saturating_sub(self.reaches()) * u64::from(RATE) / TICKS;
        const SILENCE: [i16; 8 * aac::FRAME] = [0; 8 * aac::FRAME];
        while short > 0 {
            let pairs = short.min((SILENCE.len() / 2) as u64);
            self.frames(&SILENCE[..pairs as usize * 2], out)?;
            short -= pairs;
        }
        Ok(())
    }

    fn frames(&mut self, samples: &[i16], out: &mut ts::Stream) -> Result<(), String> {
        let mut frames = Vec::new();
        let mut at = 0;
        consume(&mut self.rest, samples, |samples| {
            let next = self.next.get_or_insert(0);
            let heard = next.checked_sub(u64::from(self.encoder.delay) * TICKS / u64::from(RATE));
            *next += FRAME;
            if let (Some(frame), Some(heard)) = (self.encoder.encode(samples)?, heard) {
                let frame = ts::adts(&frame, RATE, 2)?;
                if frames.len() + frame.len() > ts::AUDIO_MAX {
                    out.sound(&frames, at)?;
                    frames.clear();
                }
                if frames.is_empty() {
                    at = heard;
                }
                frames.extend(frame);
            }
            Ok(())
        })?;
        if !frames.is_empty() {
            out.sound(&frames, at)?;
        }
        Ok(())
    }
}

/// Keep at most one partial stereo frame. Once the encoder has seen a
/// frame, even a failed call must never feed it those samples again.
fn consume(rest: &mut Vec<i16>, mut samples: &[i16], mut encode: impl FnMut(&[i16]) -> Result<(), String>) -> Result<(), String> {
    const STEREO_FRAME: usize = aac::FRAME * 2;
    if !rest.is_empty() {
        let (fill, left) = samples.split_at((STEREO_FRAME - rest.len()).min(samples.len()));
        rest.extend(fill);
        if rest.len() < STEREO_FRAME {
            return Ok(());
        }
        let result = encode(rest);
        rest.clear();
        result?;
        samples = left;
    }
    let (whole, partial) = samples.as_chunks::<STEREO_FRAME>();
    for frame in whole {
        encode(frame)?;
    }
    rest.extend_from_slice(partial);
    Ok(())
}

/// The segment being made.
struct Making {
    out: ts::Stream,
    /// What stamps are counted from: the first picture.
    start: Option<Instant>,
    /// The stamps of the segment's first picture, and of the last.
    from: u64,
    last: u64,
    sets: (Vec<u8>, Vec<u8>),
    voice: Option<Voice>,
}

impl Making {
    /// When something captured then is shown; None: before the first
    /// picture.
    fn stamp(&self, captured: Instant) -> Option<u64> {
        captured.checked_duration_since(self.start?).map(|d| (d.as_micros() * u128::from(TICKS) / 1_000_000) as u64)
    }

    /// A picture; the segment before it, if it's the first of another:
    /// how long that was, and its bytes.
    fn picture(&mut self, annex_b: &[u8], captured: Instant) -> Result<Option<(f64, Vec<u8>)>, String> {
        if annex_b.len() > ts::SEGMENT_MAX {
            return Err("the picture exceeds the live segment limit".into());
        }
        let mut key = false;
        let mut units = vec![0, 0, 0, 1, 9, 0xf0];
        for unit in video::units(annex_b) {
            match unit[0] & 0x1f {
                1..=5 => key |= unit[0] & 0x1f == 5,
                7 => self.sets.0 = unit.to_vec(),
                8 => self.sets.1 = unit.to_vec(),
                _ => {}
            }
        }
        let first = self.start.is_none();
        if first {
            // (Nothing is seen before a key frame.)
            if !key {
                return Ok(None);
            }
            self.start = Some(captured);
            self.out.tables();
        }
        // (Each is after the last, whatever the clock says.)
        let at = if first { 0 } else { self.stamp(captured).unwrap_or(0).max(self.last + 1) };
        // Publish the actual interval to the nearest millisecond. Even
        // after EXTINF rounding it must round to at most TARGETDURATION.
        let ms = (at - self.from).saturating_add(TICKS / 2000) / (TICKS / 1000);
        if ms >= LONGEST * 1000 + 500 {
            return Err("the next key frame arrived too late for the live stream".into());
        }
        let mut whole = None;
        if key && at >= self.from + SEGMENT.as_secs() * TICKS * 9 / 10 {
            if let Some(voice) = &mut self.voice {
                // (A computer that plays nothing sends no sound, and a
                // player waits for the sound it was told of.)
                voice.next.get_or_insert(self.from);
                voice.quiet(at.saturating_sub(2 * GAP), &mut self.out)?;
            }
            whole = Some((ms as f64 / 1000.0, self.out.take()));
            (self.from, self.last) = (at, at);
            self.out.tables();
        }
        self.last = at;
        for unit in key.then_some([&self.sets.0, &self.sets.1]).into_iter().flatten().map(Vec::as_slice).chain(video::units(annex_b).into_iter().filter(|u| matches!(u[0] & 0x1f, 1..=5))) {
            units.extend([0, 0, 0, 1]);
            units.extend(unit);
        }
        self.out.picture(&units, key, at)?;
        Ok(whole)
    }

    /// Whether the segment is as long as one is to be.
    fn full(&self, now: Instant) -> bool {
        self.stamp(now).is_some_and(|at| at >= self.from + SEGMENT.as_secs() * TICKS)
    }
}

/// Samples as loud as a volume (0 to 1) has them at a receiver.
fn as_loud(samples: &[i16], volume: f32) -> Vec<i16> {
    let level = decibels(volume);
    let gain = if level <= -100.0 { 0.0 } else { 10f32.powf(level / 20.0) };
    samples.iter().map(|s| (f32::from(*s) * gain) as i16).collect()
}

/// A screen shown on a receiver from before AirPlay 2. Dropped, it's
/// stopped there.
pub struct Live {
    shared: Arc<Shared>,
    making: Mutex<Making>,
    volume: AtomicU32,
    closer: Closer,
    /// Only an accepted /play hands its connection back for /stop.
    begins: Option<JoinHandle<Option<Link>>>,
    /// Why there's no sound, where it was wanted.
    silent: Option<String>,
    // (After what uses it: the list is served to the last.)
    _served: Served,
}

impl Live {
    /// Connect to `at` with the saved pairing. Ask the receiver to play
    /// once three segments are ready.
    pub fn begin(at: SocketAddr, credentials: &Credentials, options: &Options) -> Result<Live, Error> {
        Live::begin_with(at, credentials, options, GONE, || Aac::new(RATE, 2, aac::SOUND_BITRATE))
    }

    fn begin_with(at: SocketAddr, credentials: &Credentials, options: &Options, gone: Duration, audio: impl FnOnce() -> Result<Aac, String>) -> Result<Live, Error> {
        let link = Link::controlled(at, credentials, options.wait)?;
        let here = link.local().ok_or(Error::Unexpected("a connection without its ends"))?;
        let shared = Arc::new(Shared { listed: Mutex::default(), changed: Condvar::new(), trace: options.trace.clone(), on_end: options.ended.clone(), gone });
        shared.say(|| credentials.connected());
        let served = Served::giving(here.ip(), LIST, shared.clone(), "").map_err(|e| Error::File(format!("the screen couldn't be served: {e}")))?;
        let (encoder, silent) = match options.sound.then(audio) {
            Some(Ok(encoder)) => (Some(encoder), None),
            Some(Err(why)) => (None, Some(why)),
            None => (None, None),
        };
        let voice = encoder.map(|encoder| Voice { encoder, next: None, rest: Vec::new() });
        let making = Making { out: ts::Stream::new(voice.is_some()), start: None, from: 0, last: 0, sets: Default::default(), voice };
        let closer = link.closer().ok_or(Error::Unexpected("the playback connection cannot be interrupted"))?;
        let (theirs, url) = (shared.clone(), served.url.clone());
        let begins = std::thread::Builder::new().name("airplay-live".into()).spawn(move || watch(&theirs, link, &url)).map_err(|e| Error::Receiver(crate::pairing::Error::Io(e.to_string())))?;
        Ok(Live { shared, making: Mutex::new(making), volume: AtomicU32::new(options.volume.to_bits()), closer, begins: Some(begins), silent, _served: served })
    }

    /// Why no sound goes, though it was asked for.
    pub fn silent(&self) -> Option<&str> {
        self.silent.as_deref()
    }
}

/// Ask for playback once three segments are ready. Hand the connection
/// back to the owner only if the receiver accepted the request.
fn watch(shared: &Shared, mut link: Link, url: &str) -> Option<Link> {
    let over = |l: &Listed| l.stopping || l.over.is_some();
    let mut listed = shared.changed.wait_while(shared.listed.lock().unwrap(), |l| !over(l) && l.segments.len() < FIRST).unwrap();
    if over(&listed) {
        return None;
    }
    listed.requesting = true;
    drop(listed);
    let asked = ask_to_play(&mut link, url, |delay| {
        let (listed, _) = shared.changed.wait_timeout_while(shared.listed.lock().unwrap(), delay, |l| !over(l)).unwrap();
        !over(&listed)
    });
    shared.listed.lock().unwrap().requesting = false;
    shared.changed.notify_all();
    if let Err(e) = asked {
        shared.end(End::Failed(e.to_string()));
        return None;
    }
    shared.say(|| "POST /play: taken".to_owned());
    let begun = Instant::now();
    let mut listed = shared.listed.lock().unwrap();
    while !over(&listed) {
        match listed.wait_for_get(begun, Instant::now(), shared.gone) {
            Ok(left) => listed = shared.changed.wait_timeout(listed, left).unwrap().0,
            Err(why) => {
                drop(listed);
                shared.end(why);
                break;
            }
        }
    }
    Some(link)
}

impl Shows for Live {
    fn screen(&self) -> Screen {
        Screen { width: LARGEST.0, height: LARGEST.1, largest: LARGEST, fps: FASTEST, shape: None, bits: Some(BITS) }
    }

    fn lead(&self) -> Duration {
        LEAD
    }

    fn sounds(&self) -> Option<u32> {
        self.making.lock().unwrap().voice.as_ref().map(|_| RATE)
    }

    fn set_volume(&self, level: f32) {
        self.volume.store(level.to_bits(), Relaxed);
    }

    fn wants_key(&self) -> bool {
        self.making.lock().unwrap().full(Instant::now())
    }

    fn again(&self) -> Option<Duration> {
        Some(AGAIN)
    }

    fn show(&self, annex_b: &[u8], _key: bool, _size: (u32, u32), captured: Instant) -> Result<(), String> {
        if let Some(why) = self.ended() {
            return Err(why);
        }
        let whole = {
            let mut making = self.making.lock().unwrap();
            // Silence at a segment boundary also goes through the
            // encoder. Retire it on error before the next sound callback.
            making.picture(annex_b, captured).inspect_err(|_| making.voice = None)?
        };
        if let Some((seconds, bytes)) = whole {
            self.shared.say(|| format!("a segment of {seconds:.2} s, {} KB", bytes.len() / 1000));
            self.shared.listed.lock().unwrap().add_at(seconds, bytes, Instant::now())?;
            self.shared.changed.notify_all();
        }
        Ok(())
    }

    fn sound(&self, samples: &[i16], captured: Instant) {
        // (These receivers have no volume of their own for a film: what
        // they're sent is as loud as it's to be.)
        let samples = as_loud(samples, f32::from_bits(self.volume.load(Relaxed)));
        let mut making = self.making.lock().unwrap();
        let Some(at) = making.stamp(captured) else { return };
        // The next picture will end the stream if the key frame is late.
        // Never generate silence for a clock jump beyond this segment.
        if at.saturating_sub(making.from) >= (LONGEST + 1) * TICKS {
            return;
        }
        let Making { voice, out, .. } = &mut *making;
        let Some(put) = voice.as_mut().map(|v| v.put(&samples, at, out)) else { return };
        if let Err(why) = put {
            *voice = None;
            drop(making);
            self.shared.end(End::Failed(format!("sound encoding stopped: {why}")));
        }
    }

    fn end_reason(&self) -> Option<End> {
        self.shared.listed.lock().unwrap().over.clone()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        // Publish ENDLIST before waiting for the answer to /play. The
        // first playlist request can arrive on either side of that answer.
        let mut listed = self.shared.listed.lock().unwrap();
        (listed.stopping, listed.ended) = (true, true);
        self.shared.changed.notify_all();
        let (listed, _) = self.shared.changed.wait_timeout_while(listed, LEARNS, |l| l.requesting).unwrap();
        if listed.requesting {
            self.closer.close();
        }
        drop(listed);
        let link = self.begins.take().and_then(|worker| worker.join().ok().flatten());

        // The receiver can fetch the playlist before answering /play.
        // Even if that answer never comes, it needs the final playlist.
        let listed = self.shared.listed.lock().unwrap();
        if matches!(listed.over, Some(End::Stopped(_))) || (link.is_none() && listed.came.is_none()) {
            return;
        }
        let (listed, _) = self.shared.changed.wait_timeout_while(listed, LEARNS, |l| !l.told).unwrap();
        let Some(mut link) = link else { return };
        let told = listed.told;
        drop(listed);
        link.wait(Duration::from_secs(2));
        let said = link.ask("POST", "/stop", "", &[]);
        self.shared.say(|| format!("the list ended ({}), POST /stop: {}", if told { "and it knows" } else { "it didn't come to see" }, said.map_or_else(|e| e.to_string(), |a| a.status.to_string())));
    }
}

#[cfg(test)]
mod tests {
    use super::{super::fake, *};
    use crate::cast::fake::{HANG, until};

    fn options(sound: bool) -> Options {
        Options { sound, wait: HANG, ..Options::default() }
    }

    /// A picture as an encoder writes one: a key frame with its sets, or
    /// one after it; told apart by its number.
    fn picture(n: u32, key: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if key {
            out.extend([0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x28, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
        }
        out.extend([0, 0, 0, 1, if key { 0x65 } else { 0x41 }]);
        out.extend(format!("picture {n} ").bytes());
        out.extend(std::iter::repeat_n(0xa5, 700));
        out
    }

    /// `seconds` of a screen, 25 pictures a second and a key frame each
    /// second, its sound beside it, all at once.
    fn shown(live: &Live, seconds: u32, sound: bool) {
        let start = Instant::now();
        for n in 0..=seconds * 25 {
            let captured = start + Duration::from_millis(u64::from(n) * 40);
            live.show(&picture(n, n % 25 == 0), n % 25 == 0, (1280, 720), captured).unwrap();
            if sound {
                live.sound(&[1000; 1920 * 2], captured);
            }
        }
    }

    fn wait_for(tv: &Mutex<fake::Tv>, is: impl Fn(&fake::Tv) -> bool) {
        until("the receiver came that far", || is(&tv.lock().unwrap()));
    }

    /// What a stream's packets of `pid` carry, each with its stamp.
    fn carried(ts: &[u8], pid: u16) -> Vec<(u64, Vec<u8>)> {
        let mut out: Vec<(u64, Vec<u8>)> = Vec::new();
        for p in ts.chunks(188) {
            assert_eq!(p[0], 0x47);
            if u16::from_be_bytes([p[1] & 0x1f, p[2]]) != pid {
                continue;
            }
            let from = if p[3] & 0x20 == 0 { 4 } else { 5 + usize::from(p[4]) };
            if p[1] & 0x40 == 0 {
                out.last_mut().expect("a beginning").1.extend(&p[from..]);
                continue;
            }
            let h = &p[from..];
            assert_eq!(h[..3], [0, 0, 1]);
            let at = u64::from(h[9] >> 1 & 7) << 30 | u64::from(h[10]) << 22 | u64::from(h[11] >> 1) << 15 | u64::from(h[12]) << 7 | u64::from(h[13] >> 1);
            out.push((at, h[14..].to_vec()));
        }
        out
    }

    /// The whole of it: nothing asked before there's something to play,
    /// every second fetched, each beginning with a key frame and what
    /// decodes it. **And it stops**: the receiver goes on with what's
    /// live whatever it's told, till the list ends.
    #[test]
    fn a_screen_shown_and_really_stopped() {
        let (tv, at, credentials) = fake::paired("1234");
        let live = Live::begin(at, &credentials, &options(false)).unwrap();
        assert_eq!(live.sounds(), None);
        shown(&live, 2, false);
        assert_eq!(live.shared.listed.lock().unwrap().segments.len(), 2);
        // Drop joins the thread that can send /play.
        drop(live);
        assert!(tv.lock().unwrap().asked.iter().all(|a| a != "POST /play"), "asked with two seconds of it");
        assert!(!tv.lock().unwrap().playing);

        let live = Live::begin(at, &credentials, &options(false)).unwrap();
        shown(&live, 5, false);
        wait_for(&tv, |tv| tv.fetched.len() == 5);
        assert!(tv.lock().unwrap().playing && live.ended().is_none());
        drop(live);
        // The receiver reads the final playlist on a separate thread.
        wait_for(&tv, |tv| !tv.playing);
        let tv = tv.lock().unwrap();
        assert!(tv.list.ends_with("#EXT-X-ENDLIST\n"), "{}", tv.list);
        assert_eq!(tv.asked.last().map(String::as_str), Some("POST /stop"));

        let mut n = 0;
        let mut last = 0;
        for (name, ts) in &tv.fetched {
            assert_eq!(*name, format!("{}.ts", n / 25));
            // (What's in it first, so playing can begin with any of them.)
            let of = |p: &[u8]| u16::from_be_bytes([p[1] & 0x1f, p[2]]);
            assert_eq!((of(ts), of(&ts[188..])), (0, 0x1000), "{name}");
            let pictures = carried(ts, 0x100);
            assert_eq!(pictures.len(), 25);
            assert!(pictures[0].1.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]) && pictures[0].1.windows(5).any(|w| w == [0, 0, 0, 1, 0x68]));
            for (at, picture) in pictures {
                assert!(picture.starts_with(&[0, 0, 0, 1, 9]) && picture.windows(12).any(|w| w.starts_with(format!("picture {n} ").as_bytes())), "{n}");
                assert!(at > last && at.abs_diff(TICKS + n * TICKS / 25) < 10, "{n}: {at}");
                (last, n) = (at, n + 1);
            }
        }
    }

    // Hold the receiver's next playlist request until the sender is
    // shutting down. The receiver ignores /stop for a live screen.
    fn finish_between_requests(first: bool) {
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().fetches = false;
        let (taken, heard) = std::sync::mpsc::channel();
        let trace = Some(Arc::new(move |s: &str| {
            if s == "POST /play: taken" {
                taken.send(()).unwrap();
            }
        }) as Trace);
        let live = Live::begin(at, &credentials, &Options { trace, ..options(false) }).unwrap();
        shown(&live, 3, false);
        heard.recv_timeout(HANG).unwrap();
        if !first {
            let list = String::from_utf8(fake::get(&live._served.url).unwrap()).unwrap();
            assert!(!list.contains("#EXT-X-ENDLIST"));
            live.shared.end(End::Failed("sound encoding stopped: AAC error".into()));
        }
        finish(live, &tv);
        assert_eq!(tv.lock().unwrap().asked.last().map(String::as_str), Some("POST /stop"));
    }

    fn finish(live: Live, tv: &Mutex<fake::Tv>) {
        let url = live._served.url.clone();
        let shared = live.shared.clone();
        let stopping = std::thread::spawn(move || drop(live));
        let (listed, _) = shared.changed.wait_timeout_while(shared.listed.lock().unwrap(), HANG, |l| !l.ended).unwrap();
        assert!(listed.ended);
        drop(listed);
        fake::play(tv, &url);
        stopping.join().unwrap();
        let tv = tv.lock().unwrap();
        assert!(!tv.playing && tv.list.ends_with("#EXT-X-ENDLIST\n"), "{:?}", tv.asked);
    }

    #[test]
    fn a_lost_play_reply_after_the_first_fetch_still_ends_the_list() {
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().lose_reply = Some("/play");
        let live = Live::begin(at, &credentials, &options(false)).unwrap();
        shown(&live, 3, false);
        let shared = &live.shared;
        let (listed, _) = shared.changed.wait_timeout_while(shared.listed.lock().unwrap(), HANG, |l| l.over.is_none()).unwrap();
        assert!(matches!(listed.over, Some(End::Failed(_))) && listed.came.is_some() && !listed.told);
        drop(listed);
        assert!(tv.lock().unwrap().playing);
        finish(live, &tv);
        assert!(!tv.lock().unwrap().asked.iter().any(|a| a == "POST /stop"));
    }

    #[test]
    fn stop_before_the_first_playlist_request_still_ends_the_list() {
        finish_between_requests(true);
    }

    #[test]
    fn a_sound_error_between_requests_still_ends_the_list() {
        finish_between_requests(false);
    }

    #[test]
    fn a_head_request_does_not_start_playback() {
        use std::io::Read as _;
        let (tv, at, credentials) = fake::paired("1234");
        tv.lock().unwrap().fetches = false;
        let live = Live::begin(at, &credentials, &options(false)).unwrap();
        let (host, path) = live._served.url.strip_prefix("http://").unwrap().split_once('/').unwrap();
        let mut stream = TcpStream::connect(host).unwrap();
        stream.set_read_timeout(Some(HANG)).unwrap();
        write!(stream, "HEAD /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut head = String::new();
        stream.read_to_string(&mut head).unwrap();
        assert!(head.starts_with("HTTP/1.1 200"));
        let listed = live.shared.listed.lock().unwrap();
        assert!(listed.came.is_none());
        let start = Instant::now();
        assert_eq!(listed.wait_for_get(start, start + BEGINS, GONE), Err(End::Failed(NEVER_CAME.into())));
    }

    #[test]
    fn a_live_playlist_holds_early_segments_until_the_next_update() {
        let mut listed = Listed::default();
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        for n in 1..=3 {
            listed.add_at(1.0, vec![0], at(n * 1000)).unwrap();
        }
        let first = listed.text_at(at(3000));
        assert!(first.ends_with("2.ts\n"));
        listed.add_at(0.9, vec![1], at(3900)).unwrap();
        assert_eq!(listed.text_at(at(3999)), first);
        assert!(listed.text_at(at(4000)).ends_with("3.ts\n"));
        // An encoder catching up can deliver another segment at once.
        for _ in 4..11 {
            listed.add_at(1.0, vec![2], at(4010)).unwrap();
        }
        assert!(!listed.text_at(at(4010)).contains("4.ts"));
        let caught_up = listed.text_at(at(5000));
        assert!(caught_up.contains("\n4.ts\n") && caught_up.ends_with("10.ts\n"));
        listed.add_at(1.0, vec![3], at(5010)).unwrap();
        listed.ended = true;
        assert!(listed.text_at(at(5010)).ends_with("11.ts\n#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn segments_expire_after_the_longest_list_that_included_them() {
        let start = Instant::now();
        let mut listed = Listed::default();
        // The first six segments span eight seconds. Number zero leaves
        // the list at second nine and must stay available until second 19.
        for (n, second) in (2..=18).filter(|s| *s != 4).enumerate() {
            let seconds = if n == 0 || n == 2 { 2.0 } else { 1.0 };
            listed.add_at(seconds, vec![0], start + Duration::from_secs(second)).unwrap();
        }
        assert!(!listed.text_at(start + Duration::from_secs(18)).contains("\n0.ts\n"));
        assert_eq!(listed.segments.front().unwrap().number, 0);
        listed.add_at(1.0, vec![0], start + Duration::from_secs(19)).unwrap();
        assert!(listed.segments.front().unwrap().number > 0);
    }

    #[test]
    fn the_storage_limit_cannot_evict_a_promised_segment() {
        let mut listed = Listed::default();
        let now = Instant::now();
        listed.add_at(1.0, vec![42], now).unwrap();
        assert!(listed.add_at(1.0, Vec::with_capacity(STORAGE), now).is_err());
        assert_eq!(listed.segments.len(), 1);
        assert_eq!(*listed.segments[0].bytes, [42]);
        for _ in 1..MAX_SEGMENTS {
            listed.add_at(1.0, vec![0], now).unwrap();
        }
        assert!(listed.add_at(1.0, vec![0], now).is_err());
    }

    #[test]
    fn a_segment_still_being_sent_counts_towards_the_storage_limit() {
        let mut listed = Listed::default();
        let now = Instant::now();
        for n in 0..=LISTED {
            listed.add_at(1.0, vec![1], now + Duration::from_secs(n as u64)).unwrap();
        }
        let reader = listed.segments[0].bytes.clone();
        let later = now + Duration::from_secs(LISTED as u64 + 8);
        listed.add_at(1.0, vec![2], later).unwrap();
        assert_eq!(listed.segments[0].number, 0);
        drop(reader);
        listed.add_at(1.0, vec![3], later).unwrap();
        assert_eq!(listed.segments[0].number, 1);
    }

    #[test]
    fn short_segments_keep_six_seconds_in_the_playlist() {
        let mut listed = Listed::default();
        let start = Instant::now();
        for n in 0..10 {
            listed.add_at(0.9, vec![0], start + Duration::from_millis(900 * n)).unwrap();
        }
        assert_eq!(listed.text_at(start + Duration::from_secs(10)).matches("#EXTINF:").count(), 7);
    }

    #[test]
    fn a_late_key_frame_cannot_exceed_the_fixed_target() {
        let start = Instant::now();
        let mut making = Making { out: ts::Stream::new(false), start: None, from: 0, last: 0, sets: Default::default(), voice: None };
        making.picture(&picture(0, true), start).unwrap();
        let (duration, _) = making.picture(&picture(1, true), start + Duration::from_millis(2499)).unwrap().unwrap();
        assert_eq!(duration, 2.499);
        assert!(making.picture(&picture(2, true), start + Duration::from_millis(4999)).is_err());
    }

    /// At one second per segment the last six are listed. A receiver
    /// has seven more seconds to fetch one that left the list.
    #[test]
    fn the_list_moves_on() {
        let mut listed = Listed::default();
        let start = Instant::now();
        for second in 0..20 {
            listed.add_at(1.0, vec![0], start + Duration::from_secs(second)).unwrap();
        }
        let text = listed.text_at(start + Duration::from_secs(19));
        assert!(text.contains("#EXT-X-MEDIA-SEQUENCE:14\n") && text.contains("\n14.ts\n") && text.ends_with("\n19.ts\n") && !text.contains("\n13.ts\n"), "{text}");
        assert_eq!((listed.segments.len(), listed.segments[0].number), (13, 7));
    }

    #[test]
    fn the_video_still_plays_without_an_aac_encoder() {
        let (tv, at, credentials) = fake::paired("1234");
        let live = Live::begin_with(at, &credentials, &options(true), GONE, || Err("no AAC encoder".into())).unwrap();
        assert_eq!(live.silent(), Some("no AAC encoder"));
        assert_eq!(live.sounds(), None);
        shown(&live, 3, true);
        wait_for(&tv, |tv| tv.fetched.len() == 3);
        drop(live);
        for (_, ts) in &tv.lock().unwrap().fetched {
            assert!(!carried(ts, 0x100).is_empty());
            assert!(carried(ts, 0x101).is_empty());
        }
    }

    #[test]
    fn a_failed_encode_discards_samples_already_submitted() {
        let mut rest = vec![1; 10];
        let mut calls = 0;
        let result = consume(&mut rest, &[1; 6 * aac::FRAME], |_| {
            calls += 1;
            if calls == 2 { Err("stopped".into()) } else { Ok(()) }
        });
        assert!(result.is_err() && rest.is_empty());
        consume(&mut rest, &[2; 2 * aac::FRAME], |frame| {
            assert!(frame.iter().all(|&v| v == 2));
            Ok(())
        })
        .unwrap();
        rest.push(1);
        assert!(consume(&mut rest, &[1; 2 * aac::FRAME], |_| Err("stopped".into())).is_err());
        assert!(rest.is_empty());
    }

    #[test]
    fn a_gap_in_audio_is_filled_in_bounded_packets() {
        let Ok(encoder) = Aac::new(RATE, 2, aac::SOUND_BITRATE) else { return eprintln!("no libfdk-aac here") };
        let mut voice = Voice { encoder, next: Some(0), rest: Vec::new() };
        let mut out = ts::Stream::new(true);
        voice.quiet(5 * TICKS, &mut out).unwrap();
        assert_eq!(voice.reaches(), 5 * TICKS);
        let packets = carried(&out.take(), 0x101);
        assert!(packets.len() > 1);
        assert!(packets.iter().all(|(_, bytes)| !bytes.is_empty() && bytes.len() <= ts::AUDIO_MAX));
        assert!(voice.rest.capacity() <= 2 * aac::FRAME);
    }

    /// Sound beside the pictures, without a hole in it where none was
    /// captured.
    #[test]
    fn its_sound() {
        let (tv, at, credentials) = fake::paired("1234");
        let live = Live::begin(at, &credentials, &options(true)).unwrap();
        if let Some(why) = live.silent() {
            assert_eq!(live.sounds(), None);
            return eprintln!("{why}");
        }
        assert_eq!(live.sounds(), Some(RATE));
        shown(&live, 3, true);
        // (Three more seconds in which the computer plays nothing.)
        let start = live.making.lock().unwrap().start.unwrap();
        for n in 76..=150 {
            live.show(&picture(n, n % 25 == 0), n % 25 == 0, (1280, 720), start + Duration::from_millis(u64::from(n) * 40)).unwrap();
        }
        wait_for(&tv, |tv| tv.fetched.len() >= 6);
        drop(live);
        let tv = tv.lock().unwrap();
        let mut next = None;
        for (_, ts) in &tv.fetched {
            for (at, mut frames) in carried(ts, 0x101) {
                assert_eq!(at, next.unwrap_or(at), "a hole");
                let mut heard = at;
                while !frames.is_empty() {
                    assert_eq!((frames[0], frames[1]), (0xff, 0xf1));
                    let long = usize::from(frames[3] & 3) << 11 | usize::from(frames[4]) << 3 | usize::from(frames[5]) >> 5;
                    frames.drain(..long);
                    heard += FRAME;
                }
                next = Some(heard);
            }
        }
        // (To the last cut, but for what may still have been on its way.)
        let behind = (TICKS + 6 * TICKS).saturating_sub(next.expect("sound"));
        assert!(behind < TICKS / 2, "{behind}");
    }

    #[test]
    fn as_loud_as_the_computer() {
        let samples = [1000, -20_000, i16::MAX, i16::MIN];
        assert_eq!(as_loud(&samples, 1.0), samples);
        assert_eq!(as_loud(&samples, 0.0), [0; 4]);
        let half = as_loud(&samples, 0.5);
        assert!(half[0] > 0 && half[0] < 500 && half[1] < 0 && half[1] > -10_000, "{half:?}");
    }

    /// Pictures and sound that come with a stamp from before the last
    /// one's: a stream never goes back.
    #[test]
    fn never_back_in_time() {
        let mut making = Making { out: ts::Stream::new(true), start: None, from: 0, last: 0, sets: Default::default(), voice: None };
        let start = Instant::now();
        for (n, ms) in [100, 140, 140, 120, 180].into_iter().enumerate() {
            making.picture(&picture(n as u32, n == 0), start + Duration::from_millis(ms)).unwrap();
        }
        let at: Vec<u64> = carried(&making.out.take(), 0x100).into_iter().map(|(at, _)| at - TICKS).collect();
        assert_eq!(at, [0, 3600, 3601, 3602, 7200]);

        let Ok(encoder) = Aac::new(RATE, 2, aac::SOUND_BITRATE) else { return eprintln!("no libfdk-aac here") };
        let mut voice = Voice { encoder, next: None, rest: Vec::new() };
        let mut out = ts::Stream::new(true);
        voice.put(&[500; 48_000 * 2], 0, &mut out).unwrap();
        // (Half of this second has been heard.)
        voice.put(&[500; 48_000 * 2], TICKS / 2, &mut out).unwrap();
        assert!(voice.reaches().abs_diff(TICKS * 3 / 2) < 10, "{}", voice.reaches());
        // (And none for a second after it.)
        voice.put(&[500; 4_800 * 2], TICKS * 5 / 2, &mut out).unwrap();
        assert!(voice.reaches().abs_diff(TICKS * 26 / 10) < 10, "{}", voice.reaches());
    }

    /// Someone there closes it: the sender hears of it by the list no
    /// longer being asked for.
    #[test]
    fn closed_at_the_receiver() {
        let (tv, at, credentials) = fake::paired("1234");
        let (said, heard) = std::sync::mpsc::channel();
        let ended: Option<Arc<dyn Fn() + Send + Sync>> = Some(Arc::new(move || said.send(()).unwrap_or_default()));
        let live = Live::begin_with(at, &credentials, &Options { ended, ..options(false) }, Duration::from_secs(2), || unreachable!()).unwrap();
        shown(&live, 4, false);
        wait_for(&tv, |tv| !tv.list.is_empty());
        tv.lock().unwrap().leaves = true;
        heard.recv_timeout(HANG).unwrap();
        assert_eq!(live.ended().as_deref(), Some("it was stopped at the receiver"));
        assert!(live.show(&picture(0, true), true, (1280, 720), Instant::now()).is_err());
        drop(live);
        assert!(tv.lock().unwrap().asked.iter().all(|a| a != "POST /stop"));
    }
}
