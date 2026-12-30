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
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use olo_armada_proto::{
    AuthLevel, PresenceEntry, ServerPush, UserIdentity, WIRE_LEVEL, now_ms,
    presence::{PLACE_NAME_MOST, PLACES_PUSHED_EVERY_MS, PersonHere, Place, PlaceTab, PresenceSays, PresenceVia, Presenting, SAYS_LINE_MOST, Showing},
};
use olo_sync::Mutex;

#[path = "presence_queue.rs"]
mod queue;

use super::{ArmadaEngine, quick_channel::Channel};
use crate::endpoints::{LineEnd, read_line_or_end};
use olo_armada_proto::quick::{self, Notice};
use queue::{Inlet, OnDrain, Queue, Writer};

type Subs = crate::engine::PushSubs;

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
        #[cfg(test)]
        if matches!(push, ServerPush::BoardUpdated { .. })
            && let Some(before) = tests::BEFORE_BOARD_PUSH.take()
        {
            before();
        }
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
    Presence(Arc<Inlet>),
}

impl From<mpsc::SyncSender<ServerPush>> for Sender {
    fn from(tx: mpsc::SyncSender<ServerPush>) -> Self {
        Self::Plain(tx)
    }
}

impl Sender {
    /// Queues `push` and weighs it, for one app told alone.
    pub(super) fn try_send(&self, push: &Arc<WirePush>) -> Result<(), ()> {
        self.queue_up(push)?;
        self.weigh(push)
    }

    /// Queues `push`, in the order the calls come. Refused, its app is to be let go. What
    /// [`Self::weighs`] is to be given to [`Self::weigh`] next.
    pub(crate) fn queue_up(&self, push: &Arc<WirePush>) -> Result<(), ()> {
        match self {
            Self::Plain(tx) => {
                // In-process subscribers still receive complete screen lists as vectors.
                let data = push.push.clone();
                let data = if matches!(data, ServerPush::ScreenInventoryUpdated(_)) { data.for_wire(0) } else { data };
                tx.try_send(data).map_err(|_| ())
            }
            Self::Wire(tx) => tx.try_send(push.clone()).map_err(|_| ()),
            Self::Presence(inlet) => inlet.0.push(push, Instant::now()),
        }
    }

    /// Whether `push`, queued, is still to be counted for what its line weighs.
    pub(crate) fn weighs(&self, push: &WirePush) -> bool {
        self.queue().is_some_and(|queue| queue.weighs(push))
    }

    /// Counts it so, and makes its line, with none of the locks held that others wait for.
    /// Refused, its app is to be let go.
    pub(crate) fn weigh(&self, push: &Arc<WirePush>) -> Result<(), ()> {
        self.queue().map_or(Ok(()), |queue| queue.weigh(push))
    }

    fn queue(&self) -> Option<&Arc<Queue>> {
        match self {
            Self::Presence(inlet) => Some(&inlet.0),
            Self::Plain(_) | Self::Wire(_) => None,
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

/// The terminals of one app's channel, as the app attaches to them and lets them go.
pub(super) struct Terminals(Arc<Queue>);

impl Terminals {
    /// The app asks for the screen of the terminal's run `pty_id`: to be said before that is
    /// read, and with its viewers held, so that two asks are taken in the order they came.
    /// Only that run's changes are sent from here, till the app asks for another or leaves.
    pub(super) fn asked(&self, tree_id: &str, handle: &str, pty_id: &str) {
        self.0.asked(tree_id, handle, pty_id, Instant::now());
    }

    pub(super) fn left(&self, tree_id: &str, handle: &str) {
        self.0.left(tree_id, handle);
    }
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
pub(crate) fn stalled_output() -> (OutputBudget, impl Fn(), impl FnOnce(), Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let queue = Queue::new(WIRE_LEVEL, true);
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    let budget = OutputBudget { queue: queue.clone(), wake: Arc::new(move || { n.fetch_add(1, Ordering::Relaxed); }) };
    let sender = Sender::Presence(Arc::new(Inlet(queue.clone())));
    let writer = Writer(queue.clone());
    let sample = Arc::new(WirePush::new(ServerPush::SlotsChanged));
    sender.try_send(&sample).unwrap();
    let drain = move || {
        queue.take(Instant::now()).unwrap();
        queue.written();
        sender.try_send(&sample).unwrap();
    };
    (budget, drain, move || drop(writer), count)
}

/// Whether an app's channel still has something to write, for the previews that wait on it.
pub(crate) struct OutputBudget {
    queue: Arc<Queue>,
    wake: Arc<OnDrain>,
}

impl OutputBudget {
    pub(crate) fn defer(&self) -> bool {
        self.queue.defer(&self.wake)
    }
}

impl ArmadaEngine {
    pub(crate) fn preview_budget(&self, conn: u64, handle: &str) -> Option<OutputBudget> {
        let reg = self.people.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
        let c = reg.conns.get(&conn)?;
        let queue = c.tx.queue().filter(|_| c.user.handle == handle)?.clone();
        let worker = std::thread::current();
        Some(OutputBudget { queue, wake: Arc::new(move || worker.unpark()) })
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
        let wire = Arc::new(WirePush::new(push.clone()));
        let (mut told, mut evict) = (Vec::new(), Vec::new());
        {
            let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            for (&id, conn) in reg.conns.iter().filter(|(_, c)| c.user.handle == handle) {
                match conn.tx.queue_up(&wire) {
                    Ok(()) => told.push((id, conn.tx.clone())),
                    Err(()) => evict.push(id),
                }
            }
        }
        told.retain(|(id, tx)| {
            let stays = tx.weigh(&wire).is_ok();
            if !stays {
                evict.push(*id);
            }
            stays
        });
        if !evict.is_empty() {
            self.evict(&evict);
        }
        !told.is_empty()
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

    /// What waits to be written to channel `conn`, where the app asked for scoped terminals.
    pub(super) fn terminals(&self, conn: u64) -> Option<Terminals> {
        let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
        reg.conns.get(&conn)?.tx.queue().filter(|queue| queue.scoped).cloned().map(Terminals)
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
        // (A pin to draw can be large: its line is made with no lock held.)
        let ok = self.quick_sender(conn).is_some_and(|tx| tx.try_send(&wire).is_ok());
        if !ok {
            self.evict(&[conn]);
        }
        ok
    }

    /// Sends `push` to each channel in `conns` under one registry lock, returning those that
    /// were missing, closed, or full so the caller can evict them outside every lock.
    pub(crate) fn send_to_many(&self, conns: &[u64], push: &Arc<WirePush>) -> Vec<u64> {
        let (mut failed, mut weigh) = (Vec::new(), Vec::new());
        {
            let reg = self.shared.reg.lock().unwrap_or_else(|e| e.into_inner());
            for &conn in conns {
                match reg.conns.get(&conn).map(|c| &c.tx).filter(|tx| tx.queue_up(push).is_ok()) {
                    Some(tx) if tx.weighs(push) => weigh.push((conn, tx.clone())),
                    Some(_) => {}
                    None => failed.push(conn),
                }
            }
        }
        failed.extend(weigh.into_iter().filter(|(_, tx)| tx.weigh(push).is_err()).map(|(conn, _)| conn));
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
                if let Some(queue) = old_conn.tx.queue() {
                    queue.end("its app connected again");
                }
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
    let (mut removed, mut sockets) = (Vec::new(), Vec::new());
    loop {
        let wire = Arc::new(WirePush::new(ServerPush::PresenceUpdated(entries_of(reg))));
        let (evict, extra) = crate::engine::queue_for_all(&shared.subs, &wire, |sub| matches!(sub.tx, super::PushSink::Stream(_)));
        sockets.extend(extra);
        // A full queue changes the list we sent. Keep the registry locked
        // through each correction so a newer list can never overtake it.
        let before = reg.conns.len();
        removed.extend(evict.into_iter().filter_map(|id| reg.conns.remove(&id)));
        if reg.conns.len() == before {
            return (removed, sockets);
        }
    }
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
        let queue = Queue::new(presenting.wire, presenting.scoped_pty);
        let tx = Sender::Presence(Arc::new(Inlet(queue.clone())));
        let draws_pins = presenting.draws.iter().any(|d| d == olo_armada_proto::presence::DRAWS_PIN);
        let scoped_pty = presenting.scoped_pty;
        let receipts = scoped_pty && presenting.via == Some(PresenceVia::Quic) && presenting.draws.iter().any(|d| d == olo_armada_proto::presence::PTY_RECEIPTS);
        let handle = user.handle.clone();
        let conn = self.people.join(user, presenting.via.unwrap_or_default(), presenting.replaces, draws_pins, scoped_pty, tx, shutdown_sock);
        if presenting.quick == quick::VERSION
            && let Some(actor) = presenting.user
        {
            self.people.enable_answers(conn, actor, presenting.via.unwrap_or_default());
        }
        self.ports_join(conn, handle.clone(), presenting.ports, presenting.via.unwrap_or_default());
        // (Pushes on a thread of their own, as they come; this one reads what the app says.)
        // Buffer writes and flush once the channel drains so bursts batch syscalls while
        // preserving every sequence number in order and adding zero latency when idle.
        let waiting = Writer(queue.clone());
        let wrote = std::thread::Builder::new().name("armada-present".into()).spawn(move || drain_present_writer(writer, waiting, receipts.then_some(conn)));
        if let Err(e) = wrote {
            queue.end(format!("no thread could be started to write it: {e}"));
        } else {
            loop {
                let line = match read_line_or_end(&mut reader, SAYS_LINE_MOST) {
                    Ok(line) => line,
                    Err(end) => {
                        queue.end(match end {
                            LineEnd::Closed => "its app closed it".to_owned(),
                            LineEnd::TooLong => format!("its app wrote a line of more than {SAYS_LINE_MOST} bytes"),
                            LineEnd::Failed(e) => format!("reading from its app failed: {e}"),
                        });
                        break;
                    }
                };
                match serde_json::from_slice::<PresenceSays>(&line) {
                    Ok(PresenceSays::Received { conn: channel, bytes }) => {
                        if receipts && channel == conn {
                            queue.received(bytes);
                        }
                    }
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
        // (Once for each channel, however it ended: an app whose connection dropped every few
        // seconds left no word here of what dropped it.)
        if let Some(ended) = queue.ended() {
            tracing::warn!(
                conn,
                user = %handle,
                scoped_pty,
                control = ended.control,
                control_bytes = ended.control_bytes,
                output = ended.frames,
                output_bytes = ended.frame_bytes,
                terminals_behind = ended.behind,
                "a presence channel ended: {}",
                ended.why
            );
        }
        self.ports_left(conn);
        self.people.left(conn);
        // Retire the channel before clearing its visits. A job request
        // that gets the viewer lock next must see the channel is gone.
        self.clear_viewers(conn);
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

/// Writes what is queued on a channel into a 64 KiB buffer, flushed whenever nothing more is
/// due, till its senders are gone or a write fails. The socket is shut down however it ends,
/// after a failed flush too.
fn drain_present_writer(out: UnixStream, waiting: Writer, receipts: Option<u64>) {
    let queue = &waiting.0;
    let mut writer = BufWriter::with_capacity(64 * 1024, out);
    let wrote = (|| -> std::io::Result<()> {
        if let Some(conn) = receipts {
            writer.write_all(&[olo_armada_proto::presence::PTY_READY])?;
            writer.write_all(&conn.to_be_bytes())?;
        }
        loop {
            if let Some(push) = queue.take(Instant::now()) {
                if let Some(line) = push.line(queue.wire, queue.scoped) {
                    if receipts.is_some() && queue::change(&push.push).is_some() {
                        queue.sending(line.len());
                        writer.write_all(&[olo_armada_proto::presence::PTY_LINE])?;
                    }
                    writer.write_all(line.as_bytes())?;
                }
                continue;
            }
            writer.flush()?;
            queue.written();
            if !queue.wait() {
                return Ok(());
            }
        }
    })();
    if let Err(e) = wrote {
        queue.end(format!("writing to its app failed: {e}"));
    }
    let _ = writer.get_ref().shutdown(std::net::Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::PUSH_QUEUE_CAP;

    thread_local! {
        pub(super) static BEFORE_BOARD_PUSH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    #[test]
    fn a_receipt_from_another_channel_leaves_the_following_place_intact() {
        use crate::engine::tests::{person, test_engine};
        use std::io::BufRead as _;
        let (eng, _dir) = test_engine();
        let (mut app, host) = UnixStream::pair().unwrap();
        app.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        app.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
        let header = serde_json::json!({
            "user": person("sam").user, "via": "quic", "wire": WIRE_LEVEL,
            "draws": ["pin", "pty_receipts"], "scoped_pty": true
        });
        let (done, ended) = mpsc::channel();
        let service = eng.clone();
        let daemon = std::thread::spawn(move || {
            service.serve_presence(&header.to_string(), BufReader::new(host.try_clone().unwrap()), host);
            let _ = done.send(());
        });
        let mut ready = [0u8; 9];
        std::io::Read::read_exact(&mut app, &mut ready).unwrap();
        assert_eq!(ready[0], b'+');
        let mut pushes = BufReader::new(app.try_clone().unwrap()).lines();
        let read = std::cell::Cell::new(0);
        let mut next = || {
            let line = pushes.next().expect("channel ended").unwrap();
            let line = if let Some(payload) = line.strip_prefix('>') {
                read.set(read.get() + payload.len() + 1);
                payload
            } else {
                &line
            };
            serde_json::from_str::<ServerPush>(line).unwrap()
        };
        let ServerPush::Present { conn } = next() else { panic!("no presence number") };
        assert_eq!(ready[1..], conn.to_be_bytes());
        eng.people.terminals(conn).unwrap().asked("t", "shell", "run");
        for seq in 1..=5 {
            assert!(eng.people.send_to(conn, ServerPush::PtyOutput { tree_id: "t".into(), handle: "shell".into(), pty_id: Some("run".into()), seq: Some(seq), bytes: vec![b'x'; 64 << 10] }));
        }
        // Three compact 64 KiB changes fill the window. An old channel's
        // receipt, or one ahead of what was sent, cannot release the fourth.
        for expected in 1..=3 {
            loop {
                if let ServerPush::PtyOutput { seq, .. } = next() {
                    assert_eq!(seq, Some(expected));
                    break;
                }
            }
        }
        let receipt = |conn: u64, bytes: usize| serde_json::json!({ "says": "received", "conn": conn, "bytes": bytes });
        let place = serde_json::json!({ "says": "place", "place": {"tree_id": "t", "tab": "board"} });
        writeln!(app, "{}\n{}\n{place}", receipt(conn - 1, read.get()), receipt(conn, usize::MAX)).unwrap();
        loop {
            match next() {
                ServerPush::PresenceUpdated(people) if people.iter().flat_map(|p| &p.places).any(|p| p.conn == conn && p.place.tab == Some(PlaceTab::Board)) => break,
                ServerPush::PtyOutput { .. } => panic!("the terminal ran ahead of the viewer"),
                _ => {}
            }
        }
        writeln!(app, "{}\n{}", receipt(conn, read.get()), receipt(conn, 1)).unwrap();
        for expected in [4, 5] {
            assert!(matches!(next(), ServerPush::PtyOutput { seq: Some(n), .. } if n == expected));
        }
        app.shutdown(std::net::Shutdown::Both).unwrap();
        ended.recv_timeout(Duration::from_secs(10)).expect("the channel outlived the viewer");
        daemon.join().unwrap();
    }

    #[test]
    fn a_late_board_move_cannot_restore_an_item_removed_in_the_meantime() {
        use crate::engine::tests::{ask, person, test_engine};
        use olo_armada_proto::{BoardSection, Request, ResponseData};
        let (eng, _dir) = test_engine();
        let add = Request::BoardAdd { tree_id: "t".into(), section: BoardSection::Next, text: "Build".into(), owner: None };
        let Some(ResponseData::Board(board)) = ask(&eng, &person("sam"), add).data else { panic!("missing board") };
        let entry_id = board[0].id.clone();
        let updates = eng.subscribe_push();
        // A second request commits after the move read its snapshot,
        // before that snapshot reaches the subscribers.
        let other = eng.clone();
        let remove = Request::BoardRemove { tree_id: "t".into(), entry_id: entry_id.clone() };
        BEFORE_BOARD_PUSH.set(Some(Box::new(move || {
            assert!(ask(&other, &person("lee"), remove).ok);
        })));
        let moved = Request::BoardMove { tree_id: "t".into(), entry_id, section: BoardSection::Doing, owner: None };
        assert!(ask(&eng, &person("sam"), moved).ok);
        let last = updates
            .try_iter()
            .filter_map(|update| match update {
                ServerPush::BoardUpdated { entries, .. } => Some(entries),
                _ => None,
            })
            .last()
            .expect("missing board update");
        assert!(eng.db.list_board("t").unwrap().is_empty());
        assert!(last.is_empty(), "an older board put the removed item back");
    }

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
    fn a_presence_update_leaves_the_remaining_app_with_the_current_list() {
        let sam = UserIdentity { handle: "sam".into(), email: String::new(), display_name: "Sam".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let people = People::new(Subs::default());
        // The third app fills the second queue. Telling it that the
        // first app left then costs the second one its connection too.
        let (tx, _first) = mpsc::sync_channel(3);
        people.join(sam.clone(), PresenceVia::Local, None, false, false, tx, None);
        let (tx, _second) = mpsc::sync_channel(3);
        people.join(sam.clone(), PresenceVia::Local, None, false, false, tx, None);
        let (tx, updates) = mpsc::sync_channel(PUSH_QUEUE_CAP);
        let current = people.join(sam, PresenceVia::Local, None, false, false, tx, None);
        let Some(ServerPush::PresenceUpdated(entries)) = updates.try_iter().last() else { panic!("missing presence update") };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].places.iter().map(|p| p.conn).collect::<Vec<_>>(), [current]);
    }

    #[test]
    fn scoped_presence_survives_5000_tiny_pty_chunks_and_caches_wire_push_lines() {
        let queue = Queue::new(WIRE_LEVEL, true);
        queue.asked("site", "worker", "p1", Instant::now());
        let sender = Sender::Presence(Arc::new(Inlet(queue)));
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

    /// Two lists of one project's pins, sent one after the other, the first still being made
    /// into a line. The second is sent without waiting for that, and is what the app is told.
    /// An app that takes nothing is let go once such lists weigh too much. (The first was made
    /// into a line before it was queued: it came after the second and took its place, and pins
    /// that had been removed came back.)
    #[test]
    fn a_newer_list_neither_waits_for_an_older_one_being_made_nor_is_undone_by_it() {
        const HUNG: Duration = Duration::from_secs(75);
        let list = |tree: &str, pins: usize, bytes: usize| {
            let pin = serde_json::from_value(serde_json::json!({
                "tree_id": tree, "name": "status", "title": "Status", "owner": "lead",
                "data": "r".repeat(bytes), "created_at": 0, "updated_at": 0, "data_updated_at": 0,
            }));
            Arc::new(WirePush::new(ServerPush::PinsUpdated { tree_id: tree.into(), pins: vec![pin.unwrap(); pins], bands: Vec::new() }))
        };
        let subs = Subs::default();
        let queue = Queue::new(WIRE_LEVEL, true);
        let tx = super::super::PushSink::Stream(Sender::Presence(Arc::new(Inlet(queue.clone()))));
        subs.lock().unwrap().push(crate::engine::PushSub { id: 1, tx, present: Some(7), scoped_pty: true, on_full: None });
        let (older, newer) = (list("t", 2, 1), list("t", 1, 1));
        // (Held, the older one's line can't be begun. Each is sent on a thread of its own, as
        // this one is never to hold that lock and the subscribers' both.)
        let held = older.lines.lock().unwrap();
        let send = |push: &Arc<WirePush>, begun: mpsc::Sender<()>, done: mpsc::Sender<()>| {
            let (subs, push) = (subs.clone(), push.clone());
            std::thread::spawn(move || {
                crate::engine::send_push_subs_wire(&subs, &push, |_| begun.send(()).is_ok());
                let _ = done.send(());
            })
        };
        let (begun, first_begun) = mpsc::channel();
        let first = send(&older, begun, mpsc::channel().0);
        first_begun.recv_timeout(HUNG).unwrap();
        let ((begun, _second_begun), (done, second_done)) = (mpsc::channel(), mpsc::channel());
        let second = send(&newer, begun, done);
        let came = second_done.recv_timeout(HUNG);
        drop(held);
        first.join().unwrap();
        second.join().unwrap();
        assert!(came.is_ok(), "a list waited for another's line to be made");
        let told: Vec<usize> =
            std::iter::from_fn(|| queue.take(Instant::now())).filter_map(|push| if let ServerPush::PinsUpdated { pins, .. } = &push.push { Some(pins.len()) } else { None }).collect();
        assert_eq!(told, [1], "the pins told last are not the newest");

        let let_go = (0..64).map(|n| crate::engine::send_push_subs_wire(&subs, &list(&format!("b-{n}"), 1, 4 << 20), |_| true)).find(|conns| !conns.is_empty());
        assert_eq!(let_go, Some(vec![7]), "an app that takes nothing was never let go");
        assert!(subs.lock().unwrap().is_empty(), "it is still sent to");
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

        let queue = Queue::new(WIRE_LEVEL, true);
        let wp = Arc::new(WirePush::new(ServerPush::SlotsChanged));
        let sender = Sender::Presence(Arc::new(Inlet(queue.clone())));
        assert!(sender.try_send(&wp).is_ok());
        drop(sender);

        drain_present_writer(a, Writer(queue), None);
        // `b` is still alive with its write half open; `a_reader` only sees EOF because
        // `drain_present_writer` shut down `a`'s read half unconditionally.
        let n = reader_thread.join().unwrap().expect("reader on a must wake with EOF rather than timing out");
        assert_eq!(n, 0);
        drop(b);
    }
}
