//! Who is here (`olo_armada_proto::presence`): each of a person's apps holds a presence
//! channel while it is connected, and says on it what it has in front of it. Kept here, in
//! memory: who, since when, by which way in, and each app's place; pushed to people's apps
//! when it changes (a person arriving or leaving at once, a move at most every
//! `PLACES_PUSHED_EVERY_MS`, the latest), asked by `oa who`. Never an event, never written
//! down: an agent reads only what `oa who` gives it of its own tree (`people_here`).

use std::{
    collections::BTreeMap,
    io::{BufReader, BufWriter, Write as _},
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use olo_armada_proto::{
    AuthLevel, PresenceEntry, ServerPush, UserIdentity, WIRE_LEVEL, now_ms,
    presence::{PLACE_NAME_MOST, PLACES_PUSHED_EVERY_MS, PersonHere, Place, PlaceTab, PresenceSays, PresenceVia, Presenting, SAYS_LINE_MOST, Showing},
};
use olo_sync::Mutex;

use super::{ArmadaEngine, PUSH_QUEUE_CAP, quick_channel::Channel};
use olo_armada_proto::quick::{self, Notice};

type Subs = crate::engine::PushSubs;

// A terminal can repaint one short row at a time. Charging 1 KiB minimum
// evicted scoped viewers after 4,097 tiny lines (~160 KiB of text). Charge
// actual payload size with a 64-byte minimum per frame (matching compact
// framing overhead) while keeping the 4 MiB total byte budget and a bounded
// pointer slot cap so bursts cannot disconnect viewers or grow unboundedly.
const SLOT: usize = 8 << 10;
const BUDGET: usize = PUSH_QUEUE_CAP * SLOT;
const SMALLEST: usize = 64;
const PRESENCE_SLOTS: usize = 16_384;

fn charge(push: &ServerPush, scoped: bool) -> usize {
    match push {
        ServerPush::PtyOutput { bytes, .. } if scoped => bytes.len().max(SMALLEST),
        _ => SLOT,
    }
}

type WireSlot = Arc<std::sync::OnceLock<Option<Arc<str>>>>;
type WireCache = Vec<((u32, bool), WireSlot)>;

/// Shared push payload that serializes each `(wire_level, compact_pty)` JSON line at most
/// once across all connected subscribers instead of cloning and re-serializing per client.
pub(crate) struct WirePush {
    pub(crate) push: ServerPush,
    lines: Mutex<WireCache>,
}

impl WirePush {
    pub(crate) fn new(push: ServerPush) -> Self {
        Self { push, lines: Mutex::new(Vec::new()) }
    }

    pub(crate) fn line(&self, wire: u32, compact_pty: bool) -> Option<Arc<str>> {
        let slot = {
            let mut cache = self.lines.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, existing)) = cache.iter().find(|(k, _)| *k == (wire, compact_pty)) {
                existing.clone()
            } else {
                let created: WireSlot = Arc::new(std::sync::OnceLock::new());
                cache.push(((wire, compact_pty), created.clone()));
                created
            }
        };
        slot.get_or_init(|| {
            let mut json = if wire >= WIRE_LEVEL { self.push.to_json_line(compact_pty).ok()? } else { self.push.clone().for_wire(wire).to_json_line(compact_pty).ok()? };
            json.push('\n');
            Some(Arc::from(json))
        })
        .clone()
    }
}

#[derive(Clone)]
pub(crate) enum Sender {
    Plain(mpsc::SyncSender<ServerPush>),
    Wire(mpsc::SyncSender<Arc<WirePush>>),
    Presence { tx: mpsc::SyncSender<Arc<WirePush>>, left: Arc<OutputQueue>, scoped: bool },
}

impl From<mpsc::SyncSender<ServerPush>> for Sender {
    fn from(tx: mpsc::SyncSender<ServerPush>) -> Self {
        Self::Plain(tx)
    }
}

impl Sender {
    pub(super) fn try_send(&self, push: &Arc<WirePush>) -> Result<(), ()> {
        match self {
            Self::Plain(tx) => tx.try_send(push.push.clone()).map_err(|_| ()),
            Self::Wire(tx) => tx.try_send(push.clone()).map_err(|_| ()),
            Self::Presence { tx, left, scoped } => {
                let cost = charge(&push.push, *scoped);
                left.credit.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(cost)).map_err(|_| ())?;
                tx.try_send(push.clone()).map_err(|_| {
                    left.release(cost);
                })
            }
        }
    }
}

/// The people connected now, by their apps' channels.
pub(crate) struct People {
    shared: Arc<Shared>,
}

struct Shared {
    reg: Mutex<Registry>,
    /// Everyone's push streams (the engine's): who is here is pushed to all of them.
    subs: Subs,
}

#[derive(Default)]
struct Registry {
    /// The last channel's number.
    last: u64,
    conns: BTreeMap<u64, Conn>,
    /// When who is here was last pushed, and whether a push of places waits for its time.
    pushed_at: Option<Instant>,
    waiting: bool,
}

/// One app's channel: whose, since when, by which way in, what it shows, and its own push
/// stream (what is for that person alone: their notifications).
struct Conn {
    user: UserIdentity,
    since_ms: i64,
    via: PresenceVia,
    place: Place,
    typing_since_ms: Option<i64>,
    changed_ms: i64,
    tx: Sender,
    /// This channel's entry id in `push_subs`, so eviction and leave drop both together.
    sub_id: u64,
    /// Cloned presence socket shut down outside locks on eviction so both `serve_presence`
    /// threads exit cleanly instead of holding `tx` alive as a zombie.
    socket: Option<Arc<UnixStream>>,
    /// It draws a pin for its agent, asked (`Presenting::draws`).
    draws_pins: bool,
    /// Opted into scoped agent PTY delivery and compact base64 `PtyOutput`.
    scoped_pty: bool,
    quick: Option<Arc<Channel>>,
}

/// Which app is asked to draw a pin of a tree ([`People::drawer`]).
pub(crate) enum Drawer {
    /// This channel's, whose person is `user`.
    Channel { conn: u64, user: String },
    /// Every app that draws pins was asked within the last second: the soonest is free then.
    Busy(Instant),
    /// Apps are connected, and none draws pins (each older than it).
    Older,
    /// No app is connected.
    Nobody,
}

#[cfg(test)]
pub(crate) fn stalled_output() -> (OutputBudget, impl Fn(), impl FnOnce(), Arc<AtomicUsize>) {
    let queue = OutputQueue::new();
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let budget = OutputBudget { queue: queue.clone(), wake: Arc::new(move || { n.fetch_add(1, Ordering::Relaxed); }) };
    let (tx, rx) = mpsc::sync_channel(2);
    let sender = Sender::Presence { tx, left: queue.clone(), scoped: true };
    let writer = Writer(queue.clone());
    let sample = Arc::new(WirePush::new(ServerPush::SlotsChanged));
    sender.try_send(&sample).unwrap();
    let drain = move || {
        queue.release(charge(&rx.try_recv().unwrap().push, true));
        sender.try_send(&sample).unwrap();
    };
    (budget, drain, move || drop(writer), count)
}

type OnDrain = dyn Fn() + Send + Sync;

pub(crate) struct OutputQueue {
    credit: AtomicUsize,
    closed: AtomicBool,
    armed: AtomicBool,
    waiters: Mutex<Vec<std::sync::Weak<OnDrain>>>,
}

impl OutputQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            credit: AtomicUsize::new(BUDGET),
            closed: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            waiters: Mutex::new(Vec::new()),
        })
    }

    fn release(&self, cost: usize) {
        if self.credit.fetch_add(cost, Ordering::SeqCst) + cost == BUDGET {
            self.drained();
        }
    }

    fn drained(&self) {
        if self.armed.load(Ordering::SeqCst) {
            let mut waiters = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            self.armed.store(false, Ordering::SeqCst);
            for wake in waiters.drain(..).filter_map(|w| w.upgrade()) {
                wake();
            }
        }
    }
}

// Dropping the writer also releases workers when a failed write leaves
// pushes in the channel or the writer thread could not start.
struct Writer(Arc<OutputQueue>);

impl Drop for Writer {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::SeqCst);
        self.0.drained();
    }
}

pub(crate) struct OutputBudget {
    queue: Arc<OutputQueue>,
    wake: Arc<OnDrain>,
}

impl OutputBudget {
    pub(crate) fn defer(&self) -> bool {
        let q = &self.queue;
        let busy = || !q.closed.load(Ordering::SeqCst) && q.credit.load(Ordering::SeqCst) < BUDGET;
        if !busy() {
            return false;
        }
        let mut waiters = q.waiters.lock().unwrap_or_else(|e| e.into_inner());
        // Arm before checking again. A concurrent drain either sees this
        // flag or has already returned the credit we read below.
        q.armed.store(true, Ordering::SeqCst);
        if !busy() {
            q.armed.store(!waiters.is_empty(), Ordering::SeqCst);
            return false;
        }
        let wake = Arc::downgrade(&self.wake);
        waiters.retain(|w| w.strong_count() != 0);
        if !waiters.iter().any(|w| w.ptr_eq(&wake)) {
            waiters.push(wake);
        }
        true
    }
}

impl ArmadaEngine {
    pub(crate) fn preview_budget(&self, conn: u64, handle: &str) -> Option<OutputBudget> {
        let reg = self.people.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
        let c = reg.conns.get(&conn)?;
        match &c.tx {
            Sender::Presence { left, .. } if c.user.handle == handle => {
                let worker = std::thread::current();
                Some(OutputBudget { queue: left.clone(), wake: Arc::new(move || worker.unpark()) })
            }
            _ => None,
        }
    }
}

impl People {
    pub(crate) fn new(subs: Subs) -> People {
        // (Numbered on from this daemon's start, in thousandths of its milliseconds: a number
        // a daemon before it told an app is never one of this one's. From one, an app that
        // came back after a restart, replacing the channel it had, put out the same person's
        // other app, numbered the same here.)
        let last = u64::try_from(now_ms()).unwrap_or_default().saturating_mul(1000);
        People { shared: Arc::new(Shared { reg: Mutex::new(Registry { last, ..Registry::default() }), subs }) }
    }

    /// Everyone connected now, once each, their apps' places in the order they came.
    pub(crate) fn entries(&self) -> Vec<PresenceEntry> {
        entries_of(&self.shared.reg.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Sends `push` to each of `handle`'s apps here: whether any is. Channels whose queue is
    /// full or closed are collected under the lock and evicted outside it.
    pub(crate) fn tell(&self, handle: &str, push: &ServerPush) -> bool {
        let (told, evict) = {
            let wire = Arc::new(WirePush::new(push.clone()));
            let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            let mut told = false;
            let mut evict = Vec::new();
            for (&id, conn) in reg.conns.iter().filter(|(_, c)| c.user.handle == handle) {
                if conn.tx.try_send(&wire).is_ok() {
                    told = true;
                } else {
                    evict.push(id);
                }
            }
            (told, evict)
        };
        if !evict.is_empty() {
            self.evict(&evict);
        }
        told
    }

    /// The app to ask to draw a pin of `tree_id`: one that draws pins, not asked in the
    /// `every` before `now` (the engine's clock) by `asked` (each channel's last ask); of
    /// those, one showing that tree, then the one whose place changed last (its person is
    /// most likely at it).
    pub(crate) fn drawer(&self, tree_id: &str, asked: &std::collections::HashMap<u64, Instant>, every: std::time::Duration, now: Instant) -> Drawer {
        let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
        if reg.conns.is_empty() {
            return Drawer::Nobody;
        }
        let mut soonest: Option<Instant> = None;
        let mut best: Option<(bool, i64, u64, &str)> = None;
        for (id, conn) in reg.conns.iter().filter(|(_, c)| c.draws_pins) {
            if let Some(at) = asked.get(id).filter(|at| now.saturating_duration_since(**at) < every) {
                let free = *at + every;
                soonest = Some(soonest.map_or(free, |s| s.min(free)));
                continue;
            }
            let rank = (conn.place.tree_id.as_deref() == Some(tree_id), conn.changed_ms, *id, conn.user.handle.as_str());
            if best.is_none_or(|b| (rank.0, rank.1) > (b.0, b.1)) {
                best = Some(rank);
            }
        }
        match (best, soonest) {
            (Some((_, _, conn, user)), _) => Drawer::Channel { conn, user: user.trim().to_owned() },
            (None, Some(free)) => Drawer::Busy(free),
            (None, None) => Drawer::Older,
        }
    }

    /// Whose channel `conn` is (its person's handle), while it is open.
    pub(crate) fn user_of(&self, conn: u64) -> Option<String> {
        self.shared.reg.lock().unwrap_or_else(|e| e.into_inner()).conns.get(&conn).map(|c| c.user.handle.clone())
    }

    /// Whether channel `conn` opted into scoped agent PTY delivery (`Presenting::scoped_pty`).
    pub(crate) fn is_scoped_pty(&self, conn: u64) -> bool {
        self.shared.reg.lock().unwrap_or_else(|e| e.into_inner()).conns.get(&conn).is_some_and(|c| c.scoped_pty)
    }

    pub(super) fn quick(&self, conn: u64) -> Option<Arc<Channel>> {
        self.shared.reg.lock().unwrap().conns.get(&conn)?.quick.clone()
    }

    pub(super) fn quick_sender(&self, conn: u64) -> Option<Sender> {
        self.shared.reg.lock().unwrap().conns.get(&conn).map(|c| c.tx.clone())
    }

    pub(super) fn quick_push(&self, conn: u64, notice: Notice) {
        if let Some(tx) = self.quick_sender(conn)
            && tx.try_send(&Arc::new(WirePush::new(ServerPush::Quick(notice)))).is_err()
        {
            self.evict(&[conn]);
        }
    }

    fn enable_answers(&self, conn: u64, actor: UserIdentity, via: PresenceVia) {
        let Some(channel) = Channel::new(conn, actor, via) else { return };
        let ready = channel.ready();
        {
            let mut reg = self.shared.reg.lock().unwrap();
            let Some(c) = reg.conns.get_mut(&conn) else { return };
            if !c.scoped_pty || c.user.handle != channel.handle() {
                return;
            }
            c.quick = Some(Arc::new(channel));
        }
        self.quick_push(conn, ready);
    }

    /// Sends `push` to channel `conn` alone: whether it took it.
    pub(crate) fn send_to(&self, conn: u64, push: ServerPush) -> bool {
        let wire = Arc::new(WirePush::new(push));
        let ok = {
            let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            reg.conns.get(&conn).is_some_and(|c| c.tx.try_send(&wire).is_ok())
        };
        if !ok {
            self.evict(&[conn]);
        }
        ok
    }

    /// Sends `push` to each channel in `conns` under one registry lock, returning those that
    /// were missing, closed, or full so the caller can evict them outside every lock.
    pub(crate) fn send_to_many(&self, conns: &[u64], push: &Arc<WirePush>) -> Vec<u64> {
        let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
        let mut failed = Vec::new();
        for &conn in conns {
            let ok = reg.conns.get(&conn).is_some_and(|c| c.tx.try_send(push).is_ok());
            if !ok {
                failed.push(conn);
            }
        }
        failed
    }

    /// Evicts presence channels whose queue filled or closed: removes them from `reg` and
    /// `push_subs`, pushes the updated presence list, and shuts down their sockets outside all
    /// locks so `serve_presence`'s reader and writer exit at once.
    pub(crate) fn evict(&self, conns: &[u64]) {
        if conns.is_empty() {
            return;
        }
        let (evicted, extra_sockets) = {
            let mut reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = Vec::new();
            for &conn in conns {
                if let Some(c) = reg.conns.remove(&conn) {
                    removed.push(c);
                }
            }
            if removed.is_empty() {
                return;
            }
            let sub_ids: Vec<u64> = removed.iter().map(|c| c.sub_id).collect();
            {
                let mut subs = self.shared.subs.lock().unwrap_or_else(|e| e.into_inner());
                subs.retain(|s| !sub_ids.contains(&s.id));
            }
            let (mut more, extra_sockets) = push_now(&self.shared, &mut reg);
            removed.append(&mut more);
            (removed, extra_sockets)
        };
        close_evicted(evicted, extra_sockets);
    }

    /// Who is connected now, as `oa who TREE` gives them: each person once, and what each of
    /// their apps has in front of it in `tree_id` (an app showing another tree, or none,
    /// shows nothing of this one). How the host knows them, since when and by which ways in
    /// are a person's to read: `access::narrow` takes them out for an agent.
    pub(crate) fn here(&self, tree_id: &str) -> Vec<PersonHere> {
        let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
        let mut people: BTreeMap<&str, PersonHere> = BTreeMap::new();
        for conn in reg.conns.values() {
            let person = people.entry(conn.user.handle.as_str()).or_insert_with(|| PersonHere {
                handle: conn.user.handle.clone(),
                display_name: conn.user.display_name.clone(),
                showing: Vec::new(),
                known_by: Some(conn.user.auth_level.clone()),
                connected_at: Some(conn.since_ms),
                ways_in: Vec::new(),
            });
            person.connected_at = person.connected_at.map(|at| at.min(conn.since_ms));
            if !person.ways_in.contains(&conn.via) {
                person.ways_in.push(conn.via);
            }
            if conn.place.tree_id.as_deref() == Some(tree_id) {
                person.showing.push(Showing { tab: conn.place.tab, agent: conn.place.agent.clone(), typing: conn.place.typing });
            }
        }
        people.into_values().collect()
    }

    /// Each project's places now: its apps' places in it, by their channels, in their order
    /// (what decides whether a pin's source runs: `pin_source`).
    pub(crate) fn places_by_project(&self) -> BTreeMap<String, Vec<(u64, Place)>> {
        let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
        let mut by: BTreeMap<String, Vec<(u64, Place)>> = BTreeMap::new();
        for (id, conn) in &reg.conns {
            if let Some(tree) = &conn.place.tree_id {
                by.entry(tree.clone()).or_default().push((*id, conn.place.clone()));
            }
        }
        by
    }

    /// A channel of `user`'s opened (by `via`), replacing `replaces` where that is one of
    /// theirs: its number, told it first on `tx`; who is here pushed at once.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn join(&self, user: UserIdentity, via: PresenceVia, replaces: Option<u64>, draws_pins: bool, scoped_pty: bool, tx: impl Into<Sender>, socket: Option<Arc<UnixStream>>) -> u64 {
        let tx = tx.into();
        let (conn, evicted, extra_sockets) = {
            let mut reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            reg.last += 1;
            let conn = reg.last;
            // (A reconnect: the channel it had may be held still, till its network's timeout.
            // Only the same person's is let go.)
            let mut evicted = Vec::new();
            let mut replaced_sub = None;
            if let Some(old) = replaces
                && reg.conns.get(&old).is_some_and(|c| c.user.handle == user.handle)
                && let Some(old_conn) = reg.conns.remove(&old)
            {
                replaced_sub = Some(old_conn.sub_id);
                evicted.push(old_conn);
            }
            let _ = tx.try_send(&Arc::new(WirePush::new(ServerPush::Present { conn })));
            let sub_id = crate::engine::push_sub_id();
            {
                let mut subs = self.shared.subs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(old_sub) = replaced_sub {
                    subs.retain(|s| s.id != old_sub);
                }
                subs.push(crate::engine::PushSub { id: sub_id, tx: super::PushSink::Stream(tx.clone()), present: Some(conn), scoped_pty, on_full: socket.clone() });
            }
            let now = now_ms();
            reg.conns.insert(conn, Conn { user, since_ms: now, via, place: Place::default(), typing_since_ms: None, changed_ms: now, tx, sub_id, socket, draws_pins, scoped_pty, quick: None });
            let (mut more, extra_sockets) = push_now(&self.shared, &mut reg);
            evicted.append(&mut more);
            (conn, evicted, extra_sockets)
        };
        close_evicted(evicted, extra_sockets);
        conn
    }

    /// Channel `conn` says it shows `place` now: kept, and pushed when its time comes.
    fn moved(&self, conn: u64, place: Place) {
        let (evicted, extra_sockets) = {
            let mut reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            let Some(c) = reg.conns.get_mut(&conn) else { return };
            if c.place == place {
                return;
            }
            let now = now_ms();
            c.typing_since_ms = match (place.typing, c.place.typing) {
                (None, _) => None,
                (Some(into), Some(was)) if into == was && place.agent == c.place.agent => c.typing_since_ms,
                (Some(_), _) => Some(now),
            };
            c.place = place;
            c.changed_ms = now;
            places_changed(&self.shared, &mut reg)
        };
        close_evicted(evicted, extra_sockets);
    }

    /// Channel `conn` closed: its place goes at once.
    fn left(&self, conn: u64) {
        let (evicted, extra_sockets) = {
            let mut reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(removed) = reg.conns.remove(&conn) {
                {
                    let mut subs = self.shared.subs.lock().unwrap_or_else(|e| e.into_inner());
                    subs.retain(|s| s.id != removed.sub_id);
                }
                let (mut more, extra_sockets) = push_now(&self.shared, &mut reg);
                more.push(removed);
                (more, extra_sockets)
            } else {
                (Vec::new(), Vec::new())
            }
        };
        close_evicted(evicted, extra_sockets);
    }
}

/// Everyone in `reg`, once each.
fn entries_of(reg: &Registry) -> Vec<PresenceEntry> {
    let mut people: BTreeMap<&str, PresenceEntry> = BTreeMap::new();
    let mut latest: BTreeMap<&str, i64> = BTreeMap::new();
    for (id, conn) in &reg.conns {
        let place = olo_armada_proto::presence::PresencePlace {
            conn: *id,
            since_ms: conn.since_ms,
            via: conn.via,
            place: conn.place.clone(),
            typing_since_ms: conn.typing_since_ms,
            changed_ms: conn.changed_ms,
        };
        let entry = people.entry(conn.user.handle.as_str()).or_insert_with(|| PresenceEntry {
            handle: conn.user.handle.clone(),
            display_name: conn.user.display_name.clone(),
            focused_agent: None,
            auth_level: conn.user.auth_level.clone(),
            connected_at: conn.since_ms,
            places: Vec::new(),
        });
        entry.connected_at = entry.connected_at.min(conn.since_ms);
        // (What an older app reads: the agent of the app that changed last.)
        let last = latest.entry(conn.user.handle.as_str()).or_insert(i64::MIN);
        if conn.changed_ms >= *last {
            *last = conn.changed_ms;
            entry.focused_agent = conn.place.agent.clone();
        }
        entry.places.push(place);
    }
    people.into_values().collect()
}

/// Shuts down evicted presence sockets and drops their `Conn`s outside every lock.
fn close_evicted(evicted: Vec<Conn>, extra_sockets: Vec<Arc<UnixStream>>) {
    for c in &evicted {
        if let Some(sock) = &c.socket {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
    }
    for sock in extra_sockets {
        let _ = sock.shutdown(std::net::Shutdown::Both);
    }
    drop(evicted);
}

/// Who is here, pushed to everyone's stream now. Returns any presence connections evicted
/// because their push queue was full so the caller shuts down their sockets outside `reg`.
fn push_now(shared: &Shared, reg: &mut Registry) -> (Vec<Conn>, Vec<Arc<UnixStream>>) {
    reg.pushed_at = Some(Instant::now());
    let list = entries_of(reg);
    let mut evict_ids = Vec::new();
    let mut extra_sockets = Vec::new();
    // (With the registry still held: two changes are pushed in the order they were made.)
    let wire = Arc::new(WirePush::new(ServerPush::PresenceUpdated(list)));
    {
        let mut subs = shared.subs.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|sub| {
            let super::PushSink::Stream(tx) = &sub.tx else { return true };
            if tx.try_send(&wire).is_ok() {
                true
            } else {
                if let Some(conn) = sub.present {
                    evict_ids.push(conn);
                }
                if let Some(sock) = sub.on_full.clone() {
                    extra_sockets.push(sock);
                }
                false
            }
        });
    }
    let mut evicted = Vec::new();
    for id in evict_ids {
        if let Some(c) = reg.conns.remove(&id) {
            evicted.push(c);
        }
    }
    (evicted, extra_sockets)
}

/// A place changed: pushed now, where none was pushed in the last
/// `PLACES_PUSHED_EVERY_MS`; else once that much has passed, as places are then (a thread
/// waits for it, and ends: nothing waits while nobody moves).
fn places_changed(shared: &Arc<Shared>, reg: &mut Registry) -> (Vec<Conn>, Vec<Arc<UnixStream>>) {
    let every = Duration::from_millis(PLACES_PUSHED_EVERY_MS);
    let since = reg.pushed_at.map(|at| at.elapsed());
    match since {
        Some(since) if since < every => {
            if reg.waiting {
                return (Vec::new(), Vec::new());
            }
            reg.waiting = true;
            let wait = every - since;
            let later = shared.clone();
            let spawned = std::thread::Builder::new().name("armada-people".into()).spawn(move || {
                std::thread::sleep(wait);
                let (evicted, extra_sockets) = {
                    let mut reg = later.reg.lock().unwrap_or_else(|e| e.into_inner());
                    reg.waiting = false;
                    push_now(&later, &mut reg)
                };
                close_evicted(evicted, extra_sockets);
            });
            if spawned.is_err() {
                reg.waiting = false;
                return push_now(shared, reg);
            }
            (Vec::new(), Vec::new())
        }
        _ => push_now(shared, reg),
    }
}

/// A name in a place (a tree's id, an agent's handle) as kept: none where it is longer than
/// any the daemon has, or empty.
fn bounded(name: Option<String>) -> Option<String> {
    name.filter(|n| !n.is_empty() && n.chars().count() <= PLACE_NAME_MOST)
}

/// Who a channel is: as its header says (the bridge's word over QUIC and SSH; on the
/// person's own socket, their app's, as every request there is), as told (no address or
/// key), one line each and bounded; on this computer, the account's own number. None where
/// it names nobody.
fn who_presents(user: Option<UserIdentity>) -> Option<UserIdentity> {
    let user = user?;
    let said = |value: &str, most| olo_armada_proto::said_in_line(value, most);
    let handle = said(&user.handle, olo_armada_proto::presence::HANDLE_MOST)?;
    let display_name = said(&user.display_name, 80).unwrap_or_else(|| handle.clone());
    let mut told = UserIdentity { handle, display_name, ..user.as_told() };
    if let AuthLevel::LocalPeer { uid } = &mut told.auth_level {
        // SAFETY: getuid has no preconditions. (The socket is the account's alone.)
        *uid = unsafe { libc::getuid() };
    }
    if let AuthLevel::ClaimedHandle { handle, .. } = &mut told.auth_level {
        *handle = told.handle.clone();
    }
    Some(told)
}

impl ArmadaEngine {
    /// A presence channel on the person's own socket (`PRESENT {header}`): the person is
    /// here while it is open, and what it says of its place is kept; pushes are written to
    /// it as to a push stream. Read on this thread: a line past its bound, or the channel
    /// closing, ends it, and the person's place goes at once.
    pub(crate) fn serve_presence(&self, header: &str, mut reader: BufReader<UnixStream>, out: UnixStream) {
        let presenting = serde_json::from_str::<Presenting>(header).unwrap_or_default();
        let Some(user) = who_presents(presenting.user.clone()) else {
            // (An app whose person has no name: its pushes as a push stream's, and nobody
            // present. Refused, it was told nothing more and connected again and again.)
            self.serve_push_stream(out);
            return;
        };
        let Ok(writer) = out.try_clone() else { return };
        let shutdown_sock = out.try_clone().ok().map(Arc::new);
        // Reserve pointers only. Even a quiet viewer used to reserve room for
        // 512 copies of the largest ServerPush variant.
        let (tx, rx) = mpsc::sync_channel(PRESENCE_SLOTS);
        let left = OutputQueue::new();
        let tx = Sender::Presence { tx, left: left.clone(), scoped: presenting.scoped_pty };
        let draws_pins = presenting.draws.iter().any(|d| d == olo_armada_proto::presence::DRAWS_PIN);
        let scoped_pty = presenting.scoped_pty;
        let handle = user.handle.clone();
        let conn = self.people.join(user, presenting.via.unwrap_or_default(), presenting.replaces, draws_pins, scoped_pty, tx, shutdown_sock);
        if presenting.quick == quick::VERSION && let Some(actor) = presenting.user {
            self.people.enable_answers(conn, actor, presenting.via.unwrap_or_default());
        }
        self.ports_join(conn, handle, presenting.ports, presenting.via.unwrap_or_default());
        // (Pushes on a thread of their own, as they come; this one reads what the app says.)
        // Buffer writes and flush once the channel drains so bursts batch syscalls while
        // preserving every sequence number in order and adding zero latency when idle.
        let budget = Writer(left);
        let wire = presenting.wire;
        let wrote = std::thread::Builder::new().name("armada-present".into()).spawn(move || {
            drain_present_writer(rx, writer, wire, scoped_pty, budget);
        });
        if wrote.is_ok() {
            while let Some(line) = crate::endpoints::read_line_bounded(&mut reader, SAYS_LINE_MOST) {
                match serde_json::from_slice::<PresenceSays>(&line) {
                    Ok(PresenceSays::Viewing { place, visit, showing }) => {
                        let Some(app) = self.people.quick(conn) else { continue };
                        let place = self.known_place(place);
                        let Some(refresh) = app.visit(self, &place, visit, showing) else { continue };
                        self.people.moved(conn, place);
                        if refresh {
                            app.refresh(self);
                        }
                        self.sources_places_changed();
                    }
                    Ok(PresenceSays::Place { place }) => {
                        let place = self.known_place(place);
                        if let Some(app) = self.people.quick(conn) {
                            app.check_place(&place);
                        }
                        self.people.moved(conn, place);
                        self.sources_places_changed();
                    }
                    // (A newer app's word, or none: nothing.)
                    Ok(PresenceSays::Unknown) | Err(_) => {}
                }
            }
        }
        // (Closed first: its writer, woken by the push of who is here now, ends at once.)
        let _ = out.shutdown(std::net::Shutdown::Both);
        self.clear_viewers(conn);
        self.ports_left(conn);
        self.people.left(conn);
        self.sources_places_changed();
    }

    /// `place` as kept: a tree the daemon doesn't have, or an agent not in it, as none; an
    /// agent only on the Agent tab; typing only to an agent.
    fn known_place(&self, place: Place) -> Place {
        let tree_id = bounded(place.tree_id).filter(|t| self.db.has_tree(t).unwrap_or(false));
        let agent = match (&tree_id, place.tab) {
            (Some(tree), Some(PlaceTab::Agent)) => bounded(place.agent).filter(|h| self.db.has_agent(tree, h).unwrap_or(false)),
            _ => None,
        };
        let typing = place.typing.filter(|_| agent.is_some());
        Place { tab: place.tab.filter(|_| tree_id.is_some()), unlocked: place.unlocked && agent.is_some(), tree_id, agent, typing }
    }
}

/// Drain push messages into a 64 KiB `BufWriter`, flushing once each burst empties and
/// unconditionally shutting down the underlying Unix socket on exit even after a flush error.
fn drain_present_writer(rx: mpsc::Receiver<Arc<WirePush>>, out: UnixStream, wire: u32, scoped_pty: bool, budget: Writer) {
    let mut writer = BufWriter::with_capacity(64 * 1024, out);
    while let Ok(first) = rx.recv() {
        let mut current = first;
        let mut write_failed = false;
        loop {
            budget.0.release(charge(&current.push, scoped_pty));
            if let Some(line) = current.line(wire, scoped_pty)
                && writer.write_all(line.as_bytes()).is_err()
            {
                write_failed = true;
                break;
            }
            match rx.try_recv() {
                Ok(next) => current = next,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    let _ = writer.flush();
                    write_failed = true;
                    break;
                }
            }
        }
        if write_failed || writer.flush().is_err() {
            break;
        }
    }
    let _ = writer.get_ref().shutdown(std::net::Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A channel's number one daemon told an app is never another's: an app connected again
    /// to a daemon started since, saying which channel of its own it replaces, puts out none
    /// of the same person's other apps there.
    #[test]
    fn a_reconnect_to_a_daemon_started_since_puts_out_no_other_app() {
        let sam = UserIdentity { handle: "sam".into(), email: String::new(), display_name: "Sam".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let before = People::new(Subs::default());
        let (tx, _first) = mpsc::sync_channel(PUSH_QUEUE_CAP);
        let told = before.join(sam.clone(), PresenceVia::Local, None, false, false, tx, None);
        // (A restart takes longer than this.)
        std::thread::sleep(Duration::from_millis(2));
        let after = People::new(Subs::default());
        let (tx, _other) = mpsc::sync_channel(PUSH_QUEUE_CAP);
        let other_app = after.join(sam.clone(), PresenceVia::Local, None, false, false, tx, None);
        let (tx, _again) = mpsc::sync_channel(PUSH_QUEUE_CAP);
        after.join(sam, PresenceVia::Local, Some(told), false, false, tx, None);
        let here = after.entries();
        assert_eq!(here.len(), 1, "one person");
        assert!(here[0].places.iter().any(|p| p.conn == other_app), "the other app was put out: {here:?}");
        assert_eq!(here[0].places.len(), 2);
    }

    #[test]
    fn scoped_presence_survives_5000_tiny_pty_chunks_and_caches_wire_push_lines() {
        let (tx, _rx) = mpsc::sync_channel(PRESENCE_SLOTS);
        let left = OutputQueue::new();
        let sender = Sender::Presence { tx, left, scoped: true };
        for seq in 1..=5000u64 {
            let wp = Arc::new(WirePush::new(ServerPush::PtyOutput { tree_id: "site".into(), handle: "worker".into(), bytes: vec![b'x'; 40], pty_id: Some("p1".into()), seq: Some(seq) }));
            assert!(sender.try_send(&wp).is_ok(), "scoped presence evicted early at chunk {seq}");
        }

        // WirePush caches serialized JSON lines per (wire, compact_pty), sharing one
        // encode across concurrent subscriber threads.
        let wp = Arc::new(WirePush::new(ServerPush::SlotsChanged));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let wp = wp.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    wp.line(WIRE_LEVEL, true).expect("cached line")
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        for line in &results[1..] {
            assert!(Arc::ptr_eq(&results[0], line), "WirePush should reuse the same Arc<str> across concurrent readers");
        }
    }

    #[test]
    fn buffered_writer_get_ref_shutdown_wakes_peer_even_when_flush_fails() {
        use std::io::Read as _;
        let (a, b) = UnixStream::pair().unwrap();
        // Keep `b`'s write half open while closing its read half so flushing buffered
        // pushes on `a` hits EPIPE. A reader blocked on a clone of `a` can only wake
        // with Ok(0) if production teardown calls `writer.get_ref().shutdown(Both)`
        // despite the flush failure.
        let mut a_reader = a.try_clone().unwrap();
        a_reader.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        b.shutdown(std::net::Shutdown::Read).unwrap();
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 8];
            a_reader.read(&mut buf)
        });

        let (tx, rx) = mpsc::sync_channel(8);
        let left = OutputQueue::new();
        let wp = Arc::new(WirePush::new(ServerPush::SlotsChanged));
        let sender = Sender::Presence { tx, left: left.clone(), scoped: true };
        assert!(sender.try_send(&wp).is_ok());
        drop(sender);

        drain_present_writer(rx, a, WIRE_LEVEL, true, Writer(left));
        // `b` is still alive with its write half open; `a_reader` only sees EOF because
        // `drain_present_writer` shut down `a`'s read half unconditionally.
        let n = reader_thread.join().unwrap().expect("reader on a must wake with EOF rather than timing out");
        assert_eq!(n, 0);
        drop(b);
    }
}
