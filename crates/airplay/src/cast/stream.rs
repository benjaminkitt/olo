//! What's shown on its way to a Cast receiver: two streams (the picture,
//! the sound) over one UDP port, sent by a thread of their own. Each
//! frame is kept until the receiver says it has it, and the packets it
//! says it misses are sent again; packets go out a few at a time, so a
//! large picture doesn't overrun the network's queues.
//!
//! The rules are Google's own sender's (Open Screen's `sender_impl.cc`
//! and `sender_packet_router.cc`), which receivers are made to work
//! with.

use std::{
    collections::{BTreeSet, VecDeque},
    net::{SocketAddr, UdpSocket},
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::{
    rtcp::{self, Said, WHOLE},
    rtp::{Frame, HEADER, Keys},
};
use crate::mirror::clock::{EPOCH, compact};

/// Packets sent at a time, and how long till the next ones: 24 Mbit/s.
const BURST: usize = 20;
const EVERY: Duration = Duration::from_millis(10);
/// How often each stream's clock is told; and until the receiver has
/// said it knows it (it may take no packet before).
const REPORTS: Duration = Duration::from_millis(500);
const FIRST_REPORTS: Duration = Duration::from_millis(50);
/// Nothing from the receiver for this long, or nothing more of a stream
/// taken: it's gone.
pub(crate) const GONE: Duration = Duration::from_secs(15);
/// What it says is late, not newer by a clock set back, up to this far
/// behind the last (32.32 bits of seconds).
const LATE: u64 = 10 << 32;
/// Frames kept at most (their numbers go in eight bits: more could be
/// taken for one another).
const MOST: usize = 120;
/// What a frame is counted as lasting, at most, where waiting ones are
/// added up (a still screen's last picture may be a second old).
const STEP: Duration = Duration::from_millis(50);
/// Pictures may always wait to be acknowledged for this long: two at 30
/// a second, and some.
const FLOOR: Duration = Duration::from_millis(82);
/// The most packets read before what's due is looked at.
const TURN: usize = 64;

/// Which stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Which {
    Sound,
    Picture,
}

/// A stream as it was offered.
#[derive(Clone)]
pub(crate) struct Offered {
    pub source: u32,
    pub kind: u8,
    /// Its clock's ticks a second.
    pub rate: u32,
    pub keys: Keys,
}

/// A frame on its way: when each of its packets was last sent, and
/// whether that was for a second time or more.
struct Out {
    frame: Frame,
    at: Instant,
    sent: Vec<Option<(Instant, bool)>>,
    /// The receiver has said it has it.
    had: bool,
}

impl Out {
    /// How long after its last packet the receiver said it has it, the
    /// first time it does. (Nothing for one sent again: which of the two
    /// it had can't be told.)
    fn taken(&mut self, now: Instant) -> Option<Duration> {
        if std::mem::replace(&mut self.had, true) {
            return None;
        }
        let sent = self.sent.iter().map(|s| s.filter(|(_, again)| !again).map(|(at, _)| at)).collect::<Option<Vec<_>>>()?;
        Some(now.saturating_duration_since(sent.into_iter().max()?))
    }
}

struct Lane {
    offered: Offered,
    /// The next frame's number, and the next packet's.
    next: u32,
    number: u16,
    /// Frames the receiver hasn't said it has everything up to, oldest
    /// first.
    out: VecDeque<Out>,
    /// Packets to send, oldest first.
    due: BTreeSet<(u32, u16)>,
    /// The receiver has everything up to this one.
    through: i64,
    /// It has shown that it knows of the newest frame.
    known: bool,
    packets: u32,
    bytes: u32,
    /// A moment, and what it is on the stream's clock.
    clock: Option<(Instant, u32)>,
    reported: Option<Instant>,
    /// The receiver has had a report of it.
    told: bool,
    /// When what it last said of this stream was said, on its clock.
    when: Option<u64>,
    /// When it last took more of the stream, or had nothing left to take.
    moved: Instant,
    /// What it didn't take was let go, and it has taken none since.
    tried: bool,
    /// How long the newest frame it said it has took to be said so.
    trip: Option<Duration>,
    /// When anything of it was last sent.
    last: Instant,
    /// The next frame must need none before it: the receiver lost its
    /// picture, or one here was never sent. (Those that need one aren't
    /// sent meanwhile, where that was here.)
    lost: bool,
    skipped: bool,
}

impl Lane {
    fn new(offered: Offered) -> Lane {
        let number = {
            let mut n = [0u8; 2];
            let _ = getrandom::fill(&mut n);
            u16::from_be_bytes(n)
        };
        Lane {
            offered,
            next: 0,
            number,
            out: VecDeque::new(),
            due: BTreeSet::new(),
            through: -1,
            known: true,
            packets: 0,
            bytes: 0,
            clock: None,
            reported: None,
            told: false,
            when: None,
            moved: Instant::now(),
            tried: false,
            trip: None,
            last: Instant::now(),
            lost: false,
            skipped: false,
        }
    }

    /// How much of the stream waits for the receiver to have it, if one
    /// of `at` is added.
    fn waiting(&self, at: Instant) -> Duration {
        let next = self.out.iter().skip(1).map(|o| o.at).chain([at]);
        self.out.iter().zip(next).map(|(o, next)| next.saturating_duration_since(o.at).min(STEP)).sum()
    }

    /// Whether what it said at `when` was overtaken by something it said
    /// since: a frame's number goes in eight bits, so what it had long
    /// ago reads as what it has now.
    fn late(&mut self, when: Option<u64>) -> bool {
        let Some(when) = when else { return false };
        if self.when.is_some_and(|last| when < last && last - when < LATE) {
            return true;
        }
        self.when = Some(when);
        false
    }

    /// The newest frame it may have all of: every packet was sent.
    fn newest_sent(&self) -> i64 {
        let whole = self.out.iter().rev().find(|o| o.sent.iter().all(Option::is_some)).map(|o| i64::from(o.frame.id));
        whole.unwrap_or_else(|| self.out.front().map_or(i64::from(self.next), |o| i64::from(o.frame.id)) - 1)
    }

    /// What a receiver said of this stream, as of `now` (`rtt`: the least
    /// it takes there and back). True if it's news to whoever makes the
    /// frames (room again, a key frame wanted).
    fn heard(&mut self, said: Said, rtt: Duration, now: Instant) -> bool {
        match said {
            Said::Heard => {
                self.told = true;
                false
            }
            // (Said again and again until it has one, which may be on its
            // way.)
            Said::LostPicture => !self.out.iter().any(|o| o.frame.key) && !std::mem::replace(&mut self.lost, true),
            Said::Has { through, missing, has } => {
                // Its number whole: the newest one sent that ends so, or
                // one before it.
                let (newest, sent) = (i64::from(self.next) - 1, self.newest_sent());
                let through = sent - ((sent - i64::from(through)) & 0xff);
                // (An older one, come late; before the first of all.)
                if through < self.through {
                    return false;
                }
                let more = through > self.through;
                self.through = through;
                if more {
                    (self.moved, self.tried) = (now, false);
                }
                // (The soonest of them: those before a frame that was
                // missing waited for it.)
                let taken = self.out.iter_mut().filter(|o| {
                    let past = i64::from(o.frame.id) - through;
                    past <= 0 || has.iter().any(|n| i64::from(*n) == past)
                });
                self.trip = taken.filter_map(|o| o.taken(now)).min().or(self.trip);
                while self.out.front().is_some_and(|o| i64::from(o.frame.id) <= through) {
                    self.out.pop_front();
                }
                self.due.retain(|(id, _)| i64::from(*id) > through);
                self.known |= newest <= through;
                for id in has.iter().map(|n| through + i64::from(*n)) {
                    self.due.retain(|(i, _)| i64::from(*i) != id);
                    self.known |= id == newest;
                }
                for (id, n) in missing {
                    let id = through + 1 + ((i64::from(id) - through - 1) & 0xff);
                    self.known |= id == newest;
                    let Some(o) = self.out.iter().find(|o| i64::from(o.frame.id) == id) else { continue };
                    let packets = if n == WHOLE { 0..o.frame.packets() } else { n..n.saturating_add(1).min(o.frame.packets()) };
                    // (One sent within a round trip is on its way: it said
                    // so before it could have it.)
                    let there = |n: &u16| o.sent[usize::from(*n)].is_none_or(|(at, _)| now.saturating_duration_since(at) >= rtt);
                    self.due.extend(packets.filter(there).map(|n| (o.frame.id, n)));
                }
                more
            }
        }
    }

    /// Every frame on its way, forgotten, for others to be tried. False:
    /// that was done, and it took none of those either. (More of them,
    /// and the eight bits it says a number in would be another frame's.)
    fn let_go(&mut self) -> bool {
        self.out.clear();
        self.due.clear();
        !std::mem::replace(&mut self.tried, true)
    }

    /// When the newest frame's last packet is sent again, for a receiver
    /// that may not know of it (all of it lost, it can't say so).
    fn nudge(&self, delay: Duration, rtt: Duration) -> Option<Instant> {
        (!self.known && self.due.is_empty() && !self.out.is_empty()).then(|| self.last + (delay / 20).max(rtt * 2))
    }

    /// When its clock is to be told: at once the first time, and then
    /// again and again, sooner till the receiver has said it knows it.
    fn tells(&self, now: Instant) -> Option<Instant> {
        let every = if self.told { REPORTS } else { FIRST_REPORTS };
        self.clock.map(|_| self.reported.map_or(now, |r| r + every))
    }

    /// The next packet due, written into `out`; false if there is none.
    fn packet(&mut self, now: Instant, out: &mut Vec<u8>) -> bool {
        while let Some((id, n)) = self.due.pop_first() {
            let Some(o) = self.out.iter_mut().find(|o| o.frame.id == id) else { continue };
            o.frame.packet(n, self.number, self.offered.source, self.offered.kind, out);
            let sent = &mut o.sent[usize::from(n)];
            *sent = Some((now, sent.is_some()));
            self.number = self.number.wrapping_add(1);
            self.packets = self.packets.wrapping_add(1);
            self.bytes = self.bytes.wrapping_add((out.len() - HEADER) as u32);
            self.last = now;
            return true;
        }
        false
    }
}

struct State {
    sound: Option<Lane>,
    picture: Lane,
    delay: Duration,
    spent: Spent,
    /// How long a packet takes there and back: till the receiver says
    /// it has it. (Its reports say it too, in fields that some fill in
    /// wrong: one had them seconds long, and longer each time.)
    rtt: Duration,
    /// The least of them lately: what it misses it can't have said
    /// sooner than that after it was sent.
    least: Duration,
    /// When the receiver was last heard.
    heard: Instant,
    stop: bool,
}

/// The pictures' bits, held to what the receiver takes a second whatever
/// the encoder makes of them (the processor's keeps a film's pictures
/// fine at several times what it's asked for): what's over is let go
/// before the next picture, so there are fewer of them.
struct Spent {
    /// The most a second.
    most: f64,
    /// Not let go yet, as of then.
    bits: f64,
    at: Instant,
    /// Whoever makes the pictures waits for it.
    over: bool,
}

impl Spent {
    fn new(most: u32) -> Spent {
        Spent { most: f64::from(most.max(1)), bits: 0.0, at: Instant::now(), over: false }
    }

    fn left(&self, now: Instant) -> f64 {
        (self.bits - now.saturating_duration_since(self.at).as_secs_f64() * self.most).max(0.0)
    }

    /// How long till another picture may go: a quarter of a second's
    /// worth may always wait (a key frame is many times the others).
    fn wait(&self, now: Instant) -> Duration {
        Duration::from_secs_f64((self.left(now) / self.most - 0.25).max(0.0))
    }

    fn spend(&mut self, bytes: usize, now: Instant) {
        (self.bits, self.at) = (self.left(now) + bytes as f64 * 8.0, now);
        self.over = !self.wait(now).is_zero();
    }
}

impl State {
    /// A packet took `trip` there and back.
    fn took(&mut self, trip: Duration) {
        if self.rtt.is_zero() {
            (self.rtt, self.least) = (trip, trip);
        }
        self.rtt = (self.rtt * 7 + trip) / 8;
        // (It may become a longer way: known within some fifty of them.)
        self.least = trip.min(self.least + self.least / 32);
    }

    fn lane(&mut self, which: Which) -> Option<&mut Lane> {
        match which {
            Which::Sound => self.sound.as_mut(),
            Which::Picture => Some(&mut self.picture),
        }
    }

    /// Sound first: it's small, and its gaps are heard.
    fn lanes(&mut self) -> impl Iterator<Item = &mut Lane> {
        self.sound.iter_mut().chain([&mut self.picture])
    }

    /// Why it's over by `now`, if it is, for a receiver given `gone` to
    /// answer in. Its answers may go on while it takes no more of a
    /// stream. Without pictures there's nothing to show; sound that isn't
    /// taken is let go, and tried once more from here.
    fn over(&mut self, now: Instant, gone: Duration) -> Option<&'static str> {
        if now.saturating_duration_since(self.heard) > gone {
            return Some("the receiver stopped answering");
        }
        let stuck = |l: &Lane| !l.out.is_empty() && now.saturating_duration_since(l.moved) > gone;
        if stuck(&self.picture) {
            return Some("the receiver stopped taking the picture");
        }
        if let Some(sound) = self.sound.as_mut().filter(|s| stuck(s))
            && !sound.let_go()
        {
            self.sound = None;
        }
        None
    }

    /// What's due by `now` (`ntp`, the day's time then), given to `send`,
    /// which says whether the network took it, and when to look again,
    /// whatever is heard meanwhile. (`burst`: when more packets may go;
    /// `packet`: where each is written, kept from one turn to the next.)
    fn turn(&mut self, now: Instant, gone: Duration, ntp: u64, burst: &mut Instant, packet: &mut Vec<u8>, mut send: impl FnMut(&[u8]) -> bool) -> Instant {
        let (delay, rtt) = (self.delay, self.rtt);
        for lane in self.lanes() {
            // Its clock, before its first packet and then now and again.
            if let Some((at, time)) = lane.clock.filter(|_| lane.tells(now).is_some_and(|when| when <= now)) {
                let ticks = |d: Duration| (d.as_nanos() * u128::from(lane.offered.rate) / 1_000_000_000) as u32;
                let time = if now >= at { time.wrapping_add(ticks(now - at)) } else { time.wrapping_sub(ticks(at - now)) };
                send(&rtcp::report(lane.offered.source, ntp, time, lane.packets, lane.bytes));
                lane.reported = Some(now);
            }
            if lane.nudge(delay, rtt).is_some_and(|when| when <= now) {
                lane.due.extend(lane.out.back().map(|o| (o.frame.id, o.frame.packets() - 1)));
            }
        }
        if now >= *burst {
            let mut left = BURST;
            'sending: for lane in self.lanes() {
                while left > 0 && lane.packet(now, packet) {
                    left -= 1;
                    // (The network's queue full: what's lost is asked
                    // for again.)
                    if !send(packet) {
                        left = 0;
                        break 'sending;
                    }
                }
            }
            if left < BURST {
                *burst = now + EVERY;
            }
        }
        // (As it is after what went: a frame all sent now is one to nudge
        // about.)
        let mut next = now + gone;
        for lane in self.lanes() {
            let stuck = (!lane.out.is_empty()).then(|| lane.moved + gone + Duration::from_millis(1));
            let more = (!lane.due.is_empty()).then_some(*burst);
            next = [stuck, more, lane.tells(now), lane.nudge(delay, rtt)].into_iter().flatten().fold(next, Instant::min);
        }
        next
    }

    fn room(&self, which: Which, at: Instant) -> bool {
        let (lane, most) = match (which, &self.sound) {
            (Which::Sound, Some(sound)) => (sound, self.delay.max(FLOOR)),
            (Which::Sound, None) => return false,
            // (Two round trips: a packet lost, asked for and sent again;
            // never so many that they'd come too late to be shown.)
            (Which::Picture, _) => (&self.picture, (self.rtt * 2).clamp(FLOOR, (self.delay * 2 / 3).max(FLOOR))),
        };
        // (A key frame it asked for is let by: those that wait may be the
        // very ones it can't use.)
        let goes = lane.waiting(at) <= most || (which == Which::Picture && lane.lost);
        lane.out.len() < MOST && goes && (which == Which::Sound || self.spent.wait(at).is_zero())
    }
}

struct Shared {
    state: Mutex<State>,
    wake: OwnedFd,
    /// This computer's clock at a moment: where the reports' time (the
    /// day's) is counted from.
    began: (Instant, Duration),
    /// Told when there's room again or a key frame is wanted, and, with
    /// why, when it's over (never with the state held).
    news: News,
}

pub(crate) type News = Box<dyn Fn(Option<&str>) + Send + Sync>;

pub(crate) struct Stream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Stream {
    /// To the receiver's port `to`: a picture, of `bits` a second at
    /// most, and sound if there is any, each shown `delay` after it was
    /// captured. A receiver silent for `gone` is taken to have gone.
    pub fn open(to: SocketAddr, picture: Offered, bits: u32, sound: Option<Offered>, delay: Duration, gone: Duration, news: News) -> std::io::Result<Stream> {
        let any: SocketAddr = if to.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { ([0u16; 8], 0).into() };
        let socket = UdpSocket::bind(any)?;
        // (Only its packets come in then.)
        socket.connect(to)?;
        socket.set_nonblocking(true)?;
        // SAFETY: a new eventfd, ours from here on.
        let wake = unsafe {
            match libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) {
                -1 => return Err(std::io::Error::last_os_error()),
                fd => OwnedFd::from_raw_fd(fd),
            }
        };
        let state = State { sound: sound.map(Lane::new), picture: Lane::new(picture), delay, spent: Spent::new(bits), rtt: Duration::ZERO, least: Duration::ZERO, heard: Instant::now(), stop: false };
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let shared = Arc::new(Shared { state: Mutex::new(state), wake, began: (Instant::now(), since), news });
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new().name("cast-send".into()).spawn(move || run(&shared, &socket, gone))?
        };
        Ok(Stream { shared, thread: Some(thread) })
    }

    /// Whether another frame, captured at `at`, would be there in time:
    /// false while the receiver is behind with those before it.
    pub fn room(&self, which: Which, at: Instant) -> bool {
        self.shared.state.lock().unwrap().room(which, at)
    }

    /// Whether the next picture has to be one that needs none before it.
    pub fn wants_key(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.picture.lost || state.picture.skipped
    }

    /// The next frame of a stream, of the moment `at`, `time` on its
    /// clock. False: it isn't sent, being too large, or one too many
    /// waiting, or decoded from one that wasn't sent for that.
    pub fn send(&self, which: Which, key: bool, at: Instant, time: u32, data: Vec<u8>) -> bool {
        {
            let (mut state, now, bytes) = (self.shared.state.lock().unwrap(), Instant::now(), data.len());
            let Some(lane) = state.lane(which) else { return false };
            lane.skipped &= !key;
            if lane.skipped {
                return false;
            }
            let frame = if lane.out.len() < MOST { Frame::new(lane.next, key, time, data, &lane.offered.keys) } else { None };
            let Some(frame) = frame else {
                // (Sound's frames need none before them.)
                lane.skipped = which == Which::Picture;
                return false;
            };
            if lane.out.is_empty() {
                lane.moved = now;
            }
            lane.due.extend((0..frame.packets()).map(|n| (frame.id, n)));
            lane.out.push_back(Out { at, sent: vec![None; usize::from(frame.packets())], had: false, frame });
            lane.next += 1;
            lane.clock = Some((at, time));
            (lane.known, lane.lost) = (false, lane.lost && !key);
            if which == Which::Picture {
                state.spent.spend(bytes, now);
            }
        }
        self.shared.poke();
        true
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.poke();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Shared {
    fn poke(&self) {
        // SAFETY: eight bytes to our own eventfd (full: it's awake anyway).
        unsafe { libc::write(self.wake.as_raw_fd(), 1u64.to_ne_bytes().as_ptr().cast(), 8) };
    }

    /// The day's time at `t`, as NTP writes it.
    fn ntp(&self, t: Instant) -> u64 {
        compact(self.began.1 + t.saturating_duration_since(self.began.0)) + (EPOCH << 32)
    }
}

/// What came, by `recv`. (Not all of it if there's no end to it: the
/// rest waits its turn, after what there is to send.) True if it's news
/// to whoever makes the pictures.
fn hear(shared: &Shared, mut recv: impl FnMut(&mut [u8]) -> std::io::Result<usize>) -> bool {
    let (mut news, mut buf) = (false, [0u8; 2048]);
    for _ in 0..TURN {
        match recv(&mut buf) {
            Ok(n) if rtcp::is(&buf[..n]) => {
                let now = Instant::now();
                let when = rtcp::when(&buf[..n]);
                let said = rtcp::read(&buf[..n]);
                let mut state = shared.state.lock().unwrap();
                // (Each packet of its is of one stream. One of none
                // here isn't a sign that these go anywhere.)
                let Some(lane) = said.first().and_then(|(about, _)| state.lanes().find(|l| l.offered.source == *about)) else { continue };
                let late = lane.late(when);
                state.heard = now;
                if late {
                    continue;
                }
                for (about, said) in said {
                    // (Nor sooner than the next burst: where the way is
                    // no time at all, it's still reading the last.)
                    let least = state.least.max(EVERY);
                    let Some(lane) = state.lanes().find(|l| l.offered.source == about) else { continue };
                    news |= lane.heard(said, least, now);
                    if let Some(trip) = lane.trip.take() {
                        state.took(trip);
                    }
                }
            }
            Ok(_) => {}
            // (Refused: no one at that port, for now. Its silence is
            // what says it's gone.)
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::Interrupted) => {}
            Err(_) => break,
        }
    }
    news
}

/// The sending thread's work, until stopped or the receiver is gone.
fn run(shared: &Shared, socket: &UdpSocket, gone: Duration) {
    let mut burst = Instant::now();
    let mut packet = Vec::new();
    loop {
        let mut news = hear(shared, |buf| socket.recv(buf));
        let now = Instant::now();
        let next = {
            let mut state = shared.state.lock().unwrap();
            if state.stop {
                return;
            }
            if let Some(why) = state.over(now, gone) {
                drop(state);
                return (shared.news)(Some(why));
            }
            let mut next = state.heard + gone + Duration::from_millis(1);
            if state.spent.over {
                match state.spent.wait(now) {
                    Duration::ZERO => (state.spent.over, news) = (false, true),
                    // (A little past it: a hair short of it, it isn't yet.)
                    wait => next = next.min(now + wait + Duration::from_millis(1)),
                }
            }
            next.min(state.turn(now, gone, shared.ntp(now), &mut burst, &mut packet, |p| !socket.send(p).is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)))
        };
        if news {
            (shared.news)(None);
        }
        let mut fds = [libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: shared.wake.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        // (Rounded up: woken early, it would go round for nothing.)
        let ms = next.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000) as i32;
        // SAFETY: poll on two pollfds of ours, then our own eventfd read.
        unsafe {
            libc::poll(fds.as_mut_ptr(), 2, ms);
            let mut n = 0u64;
            libc::read(shared.wake.as_raw_fd(), std::ptr::from_mut(&mut n).cast(), 8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::fake::HANG;

    fn lane() -> Lane {
        Lane::new(Offered { source: 1, kind: 101, rate: 90_000, keys: Keys { key: [1; 16], mask: [2; 16] } })
    }

    fn add(l: &mut Lane, at: Instant, len: usize) {
        let f = Frame::new(l.next, l.next == 0, 0, vec![0; len], &l.offered.keys).unwrap();
        l.due.extend((0..f.packets()).map(|n| (f.id, n)));
        l.out.push_back(Out { at, sent: vec![None; usize::from(f.packets())], had: false, frame: f });
        (l.next, l.known) = (l.next + 1, false);
    }

    impl Lane {
        /// (The test's first frame is a key frame: it's there already.)
        fn sent_key(&mut self) {
            self.out.pop_front();
        }
    }

    fn sent(l: &mut Lane, now: Instant) -> usize {
        let mut p = Vec::new();
        std::iter::from_fn(|| l.packet(now, &mut p).then_some(())).count()
    }

    /// Frames kept till the receiver has them, by numbers whose top bits
    /// it doesn't say, before the first and past 256; what it misses sent
    /// again, once a round trip.
    #[test]
    fn kept_and_sent_again() {
        let (mut l, now, rtt) = (lane(), Instant::now(), Duration::from_millis(20));
        let has = |through: u8, missing: &[(u8, u16)]| Said::Has { through, missing: missing.to_vec(), has: vec![] };
        for _ in 0..3 {
            add(&mut l, now, 3000);
        }
        assert_eq!(sent(&mut l, now), 9);
        // Nothing yet (0xff: the one before the first), and two missing:
        // on their way still, then not; and so again.
        let missing = || has(0xff, &[(0, 1), (2, WHOLE), (7, 3)]);
        let again = [(0, 1), (2, 0), (2, 1), (2, 2)];
        assert!(!l.heard(missing(), rtt, now + rtt / 4));
        assert_eq!((l.out.len(), l.through, l.due.len()), (3, -1, 0));
        l.heard(missing(), rtt, now + rtt);
        assert_eq!(l.due.iter().copied().collect::<Vec<_>>(), again);
        assert_eq!(sent(&mut l, now + rtt), 4);
        l.heard(missing(), rtt, now + rtt * 3 / 2);
        assert!(l.due.is_empty());
        l.heard(missing(), rtt, now + rtt * 2);
        assert_eq!(l.due.iter().copied().collect::<Vec<_>>(), again);
        // It has the first two after all.
        assert!(l.heard(has(1, &[]), rtt, now + rtt));
        assert_eq!((l.out.len(), l.due.len()), (1, 3));
        assert!(l.known && sent(&mut l, now + rtt) == 3);
        // Older news, come late, takes nothing back.
        assert!(!l.heard(has(0, &[(1, 0)]), rtt, now + rtt * 5));
        assert_eq!((l.through, l.due.len()), (1, 0));
        for _ in 3..300 {
            add(&mut l, now, 10);
            sent(&mut l, now);
            let id = l.next - 1;
            l.heard(has(id as u8, &[]), rtt, now);
            assert_eq!((l.through, l.out.len()), (i64::from(id), 0));
        }
    }

    /// How long the way there and back is, by when it says it has a
    /// frame: the first time it does, and not of one sent twice.
    #[test]
    fn there_and_back() {
        let (mut l, now, ms) = (lane(), Instant::now(), Duration::from_millis);
        let heard = |l: &mut Lane, through: u8, missing: &[(u8, u16)], has: &[u32], at: u64| {
            l.heard(Said::Has { through, missing: missing.to_vec(), has: has.to_vec() }, ms(20), now + ms(at));
            l.trip.take()
        };
        add(&mut l, now, 3000);
        add(&mut l, now, 3000);
        sent(&mut l, now + ms(5));
        assert_eq!(heard(&mut l, 0, &[(1, 0)], &[], 25), Some(ms(20)));
        sent(&mut l, now + ms(25));
        assert_eq!(heard(&mut l, 1, &[], &[], 28), None);
        // One that has waited for the one before it.
        add(&mut l, now, 10);
        add(&mut l, now, 10);
        sent(&mut l, now + ms(30));
        assert_eq!(heard(&mut l, 1, &[(2, 0)], &[2], 60), Some(ms(30)));
        sent(&mut l, now + ms(60));
        assert_eq!(heard(&mut l, 3, &[], &[], 500), None);
    }

    /// The least there and back is known at once, and a longer way soon
    /// after it has become one.
    #[test]
    fn the_least_there_and_back() {
        let ms = Duration::from_millis;
        let mut s = State { sound: None, picture: lane(), delay: ms(400), spent: Spent::new(1), rtt: Duration::ZERO, least: Duration::ZERO, heard: Instant::now(), stop: false };
        s.took(ms(60));
        assert_eq!((s.rtt, s.least), (ms(60), ms(60)));
        s.took(ms(20));
        assert_eq!((s.rtt, s.least), (ms(55), ms(20)));
        s.took(ms(100));
        assert!(s.least < ms(21));
        (0..55).for_each(|_| s.took(ms(100)));
        assert_eq!(s.least, ms(100));
    }

    /// Sound the receiver doesn't take is let go and tried once more; how
    /// far it says it is stays right meanwhile.
    #[test]
    fn let_go_of() {
        let (mut l, now, rtt) = (lane(), Instant::now(), Duration::from_millis(20));
        let has = |through: u8| Said::Has { through, missing: vec![], has: vec![] };
        let more = |l: &mut Lane| {
            for _ in 0..MOST {
                add(l, now, 10);
            }
            sent(l, now);
        };
        more(&mut l);
        assert!(!l.heard(has(0xff), rtt, now) && l.let_go());
        assert_eq!((l.through, l.out.len(), l.due.len()), (-1, 0, 0));
        more(&mut l);
        assert!(!l.heard(has(0xff), rtt, now));
        assert_eq!((l.through, l.out.len()), (-1, MOST));
        assert!(l.heard(has(130), rtt, now));
        assert_eq!((l.through, l.out.len()), (130, 2 * MOST - 131));
        // It took some: tried again as at first, and then no more.
        assert!(l.let_go() && !l.let_go());
    }

    /// However much comes, there's an end to reading it: what's to be
    /// sent and being told to stop have their turn.
    #[test]
    fn a_flood_holds_nothing_up() {
        let shared = Shared {
            state: Mutex::new(State {
                sound: None,
                picture: lane(),
                delay: Duration::from_millis(400),
                spent: Spent::new(1),
                rtt: Duration::ZERO,
                least: Duration::ZERO,
                heard: Instant::now(),
                stop: false,
            }),
            wake: OwnedFd::from(std::fs::File::open("/dev/null").unwrap()),
            began: (Instant::now(), Duration::ZERO),
            news: Box::new(|_| {}),
        };
        let mut came = 0;
        let news = hear(&shared, |buf| {
            came += 1;
            assert!(came < 10_000, "no end to it");
            buf[..8].fill(0);
            Ok(8)
        });
        assert_eq!((news, came), (false, TURN));
    }

    /// It has a frame past one it misses: that one alone needs nothing
    /// more, and it knows of the newest.
    #[test]
    fn what_it_has_past_a_gap() {
        let (mut l, now, rtt) = (lane(), Instant::now(), Duration::from_millis(20));
        for _ in 0..3 {
            add(&mut l, now, 3000);
        }
        assert_eq!(sent(&mut l, now), 9);
        let mut heard = |missing: &[(u8, u16)], has: &[u32]| {
            l.heard(Said::Has { through: 0, missing: missing.to_vec(), has: has.to_vec() }, rtt, now + rtt);
            (l.due.iter().copied().collect::<Vec<_>>(), l.known)
        };
        assert_eq!(heard(&[(1, 2)], &[]), (vec![(1, 2)], false));
        assert_eq!(heard(&[(1, 2), (2, 0)], &[]), (vec![(1, 2), (2, 0)], true));
        // (The one it misses waits to be sent still, asked for again or
        // not.)
        assert_eq!(heard(&[], &[2]), (vec![(1, 2)], true));
        assert_eq!((l.through, l.out.len()), (0, 2));
    }

    /// What it said long ago, come late, isn't taken for what it says
    /// now, though a frame's number ends the same; nor has it any frame
    /// that wasn't all sent. A clock of its set back doesn't make it late
    /// for good.
    #[test]
    fn what_comes_late_is_told_apart() {
        let (mut l, now, rtt) = (lane(), Instant::now(), Duration::from_millis(20));
        let has = |through: u8| Said::Has { through, missing: vec![], has: vec![] };
        let second = 1u64 << 32;
        for id in 0..256u64 {
            add(&mut l, now, 10);
            sent(&mut l, now);
            assert!(!l.late(Some(100 * second + id)));
            l.heard(has(id as u8), rtt, now);
        }
        add(&mut l, now, 10);
        // Frame 256 not sent yet: 0 can only be the first of all.
        assert!(!l.heard(has(0), rtt, now));
        assert_eq!((l.through, l.out.len(), l.due.len()), (255, 1, 1));
        // Sent, only its time tells.
        sent(&mut l, now);
        assert!(l.late(Some(100 * second)) && !l.late(Some(100 * second + 255)) && !l.late(None));
        assert!(l.heard(has(0), rtt, now));
        assert_eq!((l.through, l.out.len()), (256, 0));
        assert!(!l.late(Some(3 * second)) && l.late(Some(2 * second)));
    }

    /// No more bits a second than it takes, however large the pictures:
    /// a large one is let by, and those after it wait till it's paid for.
    #[test]
    fn no_more_than_it_takes() {
        let (now, ms) = (Instant::now(), Duration::from_millis);
        let mut s = Spent::new(1_000_000);
        s.at = now;
        // (50 KB: 400 000 bits, 0.4 s of them, 0.15 more than may wait.)
        s.spend(50_000, now);
        assert!(s.over && (ms(149)..=ms(151)).contains(&s.wait(now)), "{:?}", s.wait(now));
        assert_eq!((s.wait(now + ms(151)), s.left(now + ms(500))), (Duration::ZERO, 0.0));
        s.spend(10_000, now + ms(500));
        assert!(!s.over);
        // Pictures of 20 KB as often as there's room, for ten seconds.
        let (mut s, mut bytes) = (Spent::new(1_000_000), 0);
        for t in 0..10_000 {
            if s.wait(now + ms(t)).is_zero() {
                s.spend(20_000, now + ms(t));
                bytes += 20_000;
            }
        }
        assert!((1_200_000..1_310_000).contains(&bytes), "{bytes}");
    }

    /// A receiver that goes on saying how far it is and takes no more
    /// pictures: it's over, not shown for ever as a picture that stands
    /// still. So is one that says nothing. Sound it doesn't take is let
    /// go, tried once more, and then done without.
    #[test]
    fn a_receiver_that_takes_no_more() {
        let (now, second) = (Instant::now(), Duration::from_secs(1));
        let (gone, has) = (second * 15, |through: u8| Said::Has { through, missing: vec![], has: vec![] });
        let mut s = State { sound: Some(lane()), picture: lane(), delay: Duration::from_millis(400), spent: Spent::new(1), rtt: Duration::ZERO, least: Duration::ZERO, heard: now, stop: false };
        s.picture.moved = now;
        add(&mut s.picture, now, 10);
        sent(&mut s.picture, now);
        let late = now + gone + second;
        s.heard = late;
        assert_eq!((s.over(now + gone, gone), s.over(late, gone)), (None, Some("the receiver stopped taking the picture")));
        s.picture.heard(has(0), second, late);
        assert_eq!((s.over(late, gone), s.over(late + gone + second, gone)), (None, Some("the receiver stopped answering")));
        for kept in [true, false] {
            let sound = s.sound.as_mut().unwrap();
            sound.moved = now;
            add(sound, now, 10);
            assert_eq!((s.over(late, gone), s.sound.as_ref().map(|l| l.out.len())), (None, kept.then_some(0)));
        }
    }

    /// Whoever makes the pictures is told when the next may go, with
    /// nothing said by the receiver meanwhile.
    #[test]
    fn told_when_its_paid_for() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (tx, told) = std::sync::mpsc::channel();
        let news: News = Box::new(move |over| drop(tx.send(over.map(str::to_owned))));
        let s = Stream::open(receiver.local_addr().unwrap(), lane().offered, 1_000_000, None, Duration::from_millis(400), HANG, news).unwrap();
        // (50 KB: 0.15 s of them more than may wait.)
        let now = Instant::now();
        assert!(s.send(Which::Picture, true, now, 0, vec![0; 50_000]) && !s.room(Which::Picture, now));
        // (Told, there is room: a hair sooner, there wouldn't be.)
        assert_eq!(told.recv_timeout(HANG), Ok(None));
        assert!(s.room(Which::Picture, Instant::now()));
    }

    /// A receiver that hasn't said it knows of the newest frame is sent
    /// its end again; one that has isn't.
    #[test]
    fn a_nudge() {
        let (mut l, now) = (lane(), Instant::now());
        let (delay, rtt) = (Duration::from_millis(400), Duration::from_millis(3));
        assert_eq!(l.nudge(delay, rtt), None);
        add(&mut l, now, 10);
        assert_eq!(l.nudge(delay, rtt), None);
        sent(&mut l, now);
        assert_eq!(l.nudge(delay, rtt), Some(now + delay / 20));
        assert_eq!(l.nudge(delay, delay), Some(now + delay * 2));
        l.heard(Said::Has { through: 0xff, missing: vec![(0, WHOLE)], has: vec![] }, rtt, now);
        assert_eq!(l.nudge(delay, rtt), None);
    }

    /// The sender wakes to say the end of a frame again as soon as that's
    /// due, counted from the turn that sent it, not whenever it next has
    /// something else to do.
    #[test]
    fn wakes_to_nudge_about_what_it_just_sent() {
        let now = Instant::now();
        let mut s = State {
            sound: None,
            picture: lane(),
            delay: Duration::from_millis(400),
            spent: Spent::new(1_000_000),
            rtt: Duration::from_millis(3),
            least: Duration::from_millis(3),
            heard: now,
            stop: false,
        };
        add(&mut s.picture, now, 10);
        let mut sent = 0;
        let mut turn = |now| {
            s.turn(now, HANG, 0, &mut { now }, &mut Vec::new(), |_| {
                sent += 1;
                true
            })
        };
        let next = turn(now);
        assert_eq!(next, now + Duration::from_millis(20));
        turn(next);
        assert_eq!(sent, 2);
    }

    /// A stream's clock is told until the receiver says it knows it, soon
    /// after one another: it can show no picture before that.
    #[test]
    fn a_clock_told_till_its_known() {
        let (mut l, now, ms) = (lane(), Instant::now(), Duration::from_millis);
        assert_eq!(l.tells(now), None);
        l.clock = Some((now, 0));
        assert_eq!(l.tells(now), Some(now));
        l.reported = Some(now);
        assert!(l.tells(now + ms(1)).is_some_and(|when| when <= now + ms(100)));
        l.heard(Said::Heard, ms(20), now);
        assert!(l.tells(now + ms(1)).is_some_and(|when| when >= now + ms(400)));
    }

    /// Room for a picture by how long those before it wait, a still
    /// screen's long gaps not counted.
    #[test]
    fn room() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let mut s = State { sound: None, picture: lane(), delay: ms(400), spent: Spent::new(1_000_000), rtt: ms(2), least: ms(2), heard: now, stop: false };
        assert!(s.room(Which::Picture, now) && !s.room(Which::Sound, now));
        add(&mut s.picture, now, 10);
        assert!(s.room(Which::Picture, now + ms(1000)));
        add(&mut s.picture, now + ms(33), 10);
        assert!(s.room(Which::Picture, now + ms(66)));
        add(&mut s.picture, now + ms(66), 10);
        assert!(!s.room(Which::Picture, now + ms(100)));
        // A longer way there: more may be on it, up to two thirds of the
        // delay.
        s.rtt = ms(80);
        assert!(s.room(Which::Picture, now + ms(100)));
        for n in 3..9 {
            add(&mut s.picture, now + ms(33 * n), 10);
        }
        s.rtt = ms(900);
        assert!(!s.room(Which::Picture, now + ms(300)));
        // But for a key frame it asks for: those waiting may be what it
        // can't use. One, unless there are too many bits on their way.
        s.picture.sent_key();
        assert!(s.picture.heard(Said::LostPicture, ms(2), now) && s.room(Which::Picture, now + ms(300)));
        s.spent.spend(1_000_000, now + ms(300));
        assert!(!s.room(Which::Picture, now + ms(300)));
    }
}
