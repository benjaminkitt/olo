//! What waits to be written on one app's presence channel.
//!
//! An app that asked for scoped terminals (`Presenting::scoped_pty`) has two lanes:
//!
//! - **Control** has what the host says of its agents, pins, questions and the rest. It is
//!   written first. An app that falls too far behind on it is let go, and connects again.
//! - **Output** has the numbered changes of the terminals the app shows. An app that falls
//!   behind on a terminal stays connected. The terminal's further changes are let go, and
//!   once those queued are written the app is told the newest one. It finds the numbers
//!   between missing and asks for the screen again, as it does at any gap (`TermSync`).
//!
//! Both shared one lane until issue #246: a terminal that wrote faster than a far link
//! could carry filled it, and closed its viewer's whole connection every few seconds. An
//! app from before scoped terminals can't find what it missed, so it keeps the one lane
//! and is let go when that is full.

use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use olo_armada_proto::ServerPush;
use olo_sync::{Condvar, Mutex, MutexGuard};

use super::WirePush;
use crate::engine::PUSH_QUEUE_CAP;

/// The most the control lane holds. (The one lane of an app from before scoped terminals has
/// [`PUSH_QUEUE_CAP`] pushes of any size.)
const CONTROL_BYTES: usize = 8 << 20;
const CONTROL_PUSHES: usize = 4096;
/// The most it holds of lists told whole ([`whole_list`]), counted apart from the rest: one
/// project's pins can be more than all of [`CONTROL_BYTES`], and whatever was said beside
/// them then put a healthy app out.
const LISTS_BYTES: usize = 64 << 20;

/// The most the output lane holds, and the least a change in it counts for: a terminal can
/// redraw a short row at a time.
const OUTPUT_BYTES: usize = 4 << 20;
const OUTPUT_FRAMES: usize = 8192;
const OUTPUT_LEAST: usize = 64;

/// How long an app that fell behind on a terminal waits to be told so ([`Terminal::due`]).
/// The most is past the longest an app waits for an answer (35 s over SSH) and a quarter
/// more: held for less, an app whose answers took longer threw each of them away.
const HOLD_LEAST: Duration = Duration::from_millis(200);
const HOLD_MOST: Duration = Duration::from_secs(45);
/// How many asks go by one measure of the app's answers ([`Late`]), and are held for as long
/// as it says. The next is held for hardly any time, and measures them anew.
const HELD_ASKS: u8 = 3;

const BEHIND: &str = "it fell too far behind what the host said";

pub(super) type OnDrain = dyn Fn() + Send + Sync;

/// A terminal's numbered change: its tree, handle, run, and what it counts for. Only a
/// numbered one can be let go: an app finds what it missed by the numbers.
pub(super) fn change(push: &ServerPush) -> Option<(&str, &str, &str, usize)> {
    match push {
        ServerPush::PtyOutput { tree_id, handle, pty_id: Some(pty_id), seq: Some(_), bytes } => Some((tree_id, handle, pty_id, bytes.len().max(OUTPUT_LEAST))),
        ServerPush::PtyResized { tree_id, handle, pty_id, .. } | ServerPush::PtyScrollback { tree_id, handle, pty_id, .. } => Some((tree_id, handle, pty_id, OUTPUT_LEAST)),
        _ => None,
    }
}

/// Which list `push` tells whole, if it does: the same list told again makes this one
/// needless. (A project's pins can be megabytes, told again at each change: without this a
/// few of them filled the lane while a link stalled.) A partial screen inventory
/// leaves the previous list in force for each source that did not answer.
fn whole_list(push: &ServerPush) -> Option<(std::mem::Discriminant<ServerPush>, &str)> {
    use ServerPush::*;
    let of = match push {
        PinsUpdated { tree_id, .. } | BoardUpdated { tree_id, .. } | DeliveriesUpdated { tree_id, .. } => tree_id,
        VaultUpdated(vault) => &vault.tree_id,
        PresenceUpdated(_) | TreesUpdated(_) | PoolUpdated(_) | ProvidersUpdated(_) | ScreensUpdated(_) => "",
        ScreenInventoryUpdated(view) if view.complete => "",
        _ => return None,
    };
    Some((std::mem::discriminant(push), of))
}

/// A terminal the app shows, from when it asks for its screen till it leaves it.
struct Terminal {
    tree_id: String,
    handle: String,
    /// The run whose screen the app last asked for. Another's changes have no place in it: a
    /// run before it can still have one on its way here, and a run after it is asked for once
    /// its start is told.
    run: String,
    /// The newest change let go before the app last asked, written first: refused its answer,
    /// the app still finds that it missed something. It counts for nothing in the lane, which
    /// others may have filled. One let go since takes its place ([`Behind::newest`]), so a
    /// terminal has one change at most beside the lane.
    first: Option<Arc<WirePush>>,
    queued: VecDeque<(Arc<WirePush>, usize)>,
    behind: Option<Behind>,
    /// When the app last asked for its screen.
    asked: Instant,
    late: Option<Late>,
}

/// How long the app's answers take, as far as its asks tell. Told that it fell behind before
/// the screen it asked for has come, an app from before issue #246 throws that screen away and
/// asks again: under a terminal that never stops writing, a fixed wait shorter than a slow
/// link needs would show it nothing new, ever.
///
/// The app asks again once it was told and has its last answer, whichever comes later. So no
/// answer takes longer than from one ask to the next. Where it asks long after it was told,
/// that is what the answer took. Where it asks at once, the answer may have come long before.
struct Late {
    /// From when the app was told till it asked.
    by: Duration,
    /// From the ask before till that one.
    takes: Duration,
    /// How many asks went by this.
    asks: u8,
    /// When the app last asked once told.
    at: Instant,
}

/// Whether `at` is so long ago that no answer asked for then is still on its way.
fn long_past(at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(at) > HOLD_MOST
}

/// An app behind on a terminal: changes of it were let go since the app last asked.
struct Behind {
    since: Instant,
    /// How many were let go, and the newest, which the app is not yet told of.
    lost: usize,
    newest: Option<Arc<WirePush>>,
    /// When the app was first told, and last.
    told: Option<(Instant, Instant)>,
}

impl Terminal {
    fn new(tree_id: &str, handle: &str, run: &str, asked: Instant) -> Terminal {
        Terminal { tree_id: tree_id.to_owned(), handle: handle.to_owned(), run: run.to_owned(), first: None, queued: VecDeque::new(), behind: None, asked, late: None }
    }

    /// `push` let go. Whether the writer has a new time to wake at.
    fn let_go(&mut self, push: &Arc<WirePush>, now: Instant) -> bool {
        // (Told a while ago, the app asked for nothing: it had a screen that held the change
        // it was told of. This is another time it falls behind.)
        if self.behind.as_ref().is_some_and(|b| b.newest.is_none() && b.told.is_some_and(|(_, last)| long_past(last, now))) {
            self.behind = None;
        }
        if self.behind.is_none() {
            self.forget_old_measure(now);
        }
        // (The lane is full then, so what waits for the channel to be idle waits on that.)
        self.first = None;
        let behind = self.behind.get_or_insert(Behind { since: now, lost: 0, newest: None, told: None });
        behind.lost = behind.lost.saturating_add(1);
        behind.newest.replace(push.clone()).is_none()
    }

    /// How late the app's answers were says nothing of the link once the terminal has been in
    /// step for a while.
    fn forget_old_measure(&mut self, now: Instant) {
        self.late.take_if(|late| long_past(late.at, now));
    }

    /// When the app is to be told of the newest change let go: once its answer must be in, by
    /// the last measure and a quarter more. But no longer after it fell behind than four
    /// times as long as that answer was late: a terminal in step for half a minute before it
    /// fell behind says nothing of a slow answer, and its app asked at once.
    fn due(&self) -> Option<Instant> {
        let behind = self.behind.as_ref().filter(|b| b.newest.is_some() && self.queued.is_empty())?;
        let (asked, fell) = behind.told.map_or((self.asked, behind.since), |(_, last)| (last, last));
        let soonest = fell + HOLD_LEAST;
        Some(match &self.late {
            Some(late) => {
                // A gap and an answer can arrive together. Repeating a zero
                // delay then makes an older viewer discard every answer.
                let room = if late.by.is_zero() && asked + late.takes == soonest { Duration::from_millis(1) } else { 4 * late.by };
                (asked + (late.takes + late.takes / 4).min(HOLD_MOST)).min(soonest + room).max(soonest)
            }
            None => soonest,
        })
    }

    fn tell(&mut self, now: Instant) -> Option<Arc<WirePush>> {
        self.due().filter(|due| *due <= now)?;
        let behind = self.behind.as_mut()?;
        let push = behind.newest.take()?;
        behind.told = Some((behind.told.map_or(now, |(first, _)| first), now));
        // (The one change let go, late: nothing is missing.)
        if behind.lost == 1 {
            self.behind = None;
        }
        Some(push)
    }

    /// The app asks for the screen of its run `run`.
    fn ask(&mut self, run: &str, now: Instant) {
        if self.run != run {
            *self = Terminal::new(&self.tree_id, &self.handle, run, now);
            return;
        }
        let last = std::mem::replace(&mut self.asked, now);
        // (An app in step that asks again goes on from what is queued.)
        let Some(behind) = self.behind.take() else {
            self.forget_old_measure(now);
            return;
        };
        // Reselecting the terminal long after the last gap tells us nothing
        // about how long the screen took to arrive.
        if let Some((told, recent)) = behind.told
            && !long_past(recent, now)
        {
            let (by, takes) = (now.saturating_duration_since(told), now.saturating_duration_since(last));
            match &mut self.late {
                Some(late) if by < late.by && late.asks < HELD_ASKS => (late.asks, late.at) = (late.asks + 1, now),
                late => *late = Some(Late { by, takes, asks: 1, at: now }),
            }
        } else {
            self.forget_old_measure(now);
        }
        self.queued.clear();
        self.first = behind.newest.or(self.first.take());
    }
}

#[derive(Default)]
struct State {
    /// Each with what it weighs, nothing till that is known ([`Queue::weigh`]).
    control: VecDeque<(Arc<WirePush>, usize)>,
    /// Of `control`, the lists told whole apart from the rest.
    control_bytes: usize,
    previous_agent: bool,
    list_bytes: usize,
    terminals: Vec<Terminal>,
    /// Of every terminal's `queued`.
    frames: usize,
    frame_bytes: usize,
    /// Whose turn it is, where more than one terminal has output waiting.
    turn: usize,
    /// What was taken isn't all written yet.
    writing: bool,
    /// Both stay zero unless the QUIC bridge offers receipts.
    sent: u64,
    received: u64,
    asleep: bool,
    /// No sender is left.
    over: bool,
    /// The writer is gone.
    closed: bool,
    waiters: Vec<Weak<OnDrain>>,
    ended: Option<Ended>,
}

/// Why a channel ended, and what waited on it then: numbers, for the log.
#[derive(Clone, Debug)]
pub(super) struct Ended {
    pub why: String,
    pub control: usize,
    pub control_bytes: usize,
    pub frames: usize,
    pub frame_bytes: usize,
    pub behind: usize,
}

impl State {
    fn output_paused(&self) -> bool {
        self.sent.saturating_sub(self.received) >= olo_armada_proto::presence::PTY_WINDOW
    }

    fn has_output(&self) -> bool {
        self.frames > 0 || self.terminals.iter().any(|t| t.first.is_some())
    }

    /// Whether something can be written now.
    fn ready(&self) -> bool {
        !self.control.is_empty() || (!self.output_paused() && self.has_output())
    }

    fn busy(&self) -> bool {
        !self.closed && (self.writing || !self.control.is_empty() || self.has_output())
    }

    /// Those that wait for the channel to be idle, where it is: to be woken once this is
    /// unlocked.
    fn idle(&mut self) -> Vec<Weak<OnDrain>> {
        if self.busy() { Vec::new() } else { std::mem::take(&mut self.waiters) }
    }

    fn end(&mut self, why: impl Into<String>) {
        if self.ended.is_none() {
            let behind = self.terminals.iter().filter(|t| t.behind.is_some()).count();
            self.ended = Some(Ended { why: why.into(), control: self.control.len(), control_bytes: self.control_bytes + self.list_bytes, frames: self.frames, frame_bytes: self.frame_bytes, behind });
        }
    }

    /// `push` in the control lane, or false where that has all the pushes it may.
    fn control(&mut self, push: &Arc<WirePush>, scoped: bool) -> bool {
        // Only adjacent samples of the same saved view can replace
        // one another. Even a numbered change in the other lane is a
        // boundary. Preserve transitions and older, unordered views.
        let sample = scoped && matches!(push.push, ServerPush::AgentUpdated(_));
        if sample && self.previous_agent
            && let Some((last, _)) = self.control.back()
            && let (ServerPush::AgentUpdated(old), ServerPush::AgentUpdated(new)) = (&last.push, &push.push)
            && old.agent_id == new.agent_id && old.view_order > 0 && old.view_order <= new.view_order
            && old.updated_at == new.updated_at
        {
            let mut comparable = old.clone();
            comparable.view_order = new.view_order;
            comparable.resources = new.resources.clone();
            if comparable == *new {
                let (_, counted) = self.control.pop_back().unwrap();
                self.control_bytes -= counted;
            }
        }
        self.previous_agent = sample;
        let list = whole_list(&push.push).filter(|_| scoped);
        if list.is_some()
            && let Some(at) = self.control.iter().rposition(|(old, _)| whole_list(&old.push) == list)
            && let Some((_, weight)) = self.control.remove(at)
        {
            self.list_bytes -= weight;
        }
        if self.control.len() >= if scoped { CONTROL_PUSHES } else { PUSH_QUEUE_CAP } {
            return false;
        }
        self.control.push_back((push.clone(), 0));
        true
    }

    /// `push`, queued before, counts for `weight`: whether there is room for that. (Written by
    /// now, or another list in its place, it counts for nothing.)
    fn weigh(&mut self, push: &Arc<WirePush>, weight: usize) -> bool {
        let Some((_, counted)) = self.control.iter_mut().rev().find(|(queued, counted)| *counted == 0 && Arc::ptr_eq(queued, push)) else { return true };
        *counted = weight;
        let (held, most) = if whole_list(&push.push).is_some() { (&mut self.list_bytes, LISTS_BYTES) } else { (&mut self.control_bytes, CONTROL_BYTES) };
        // (One alone is taken whatever its size: refused, the app would connect again only to
        // be sent it again.)
        let room = *held == 0 || *held + weight <= most;
        *held += weight;
        room
    }

    /// Whether the writer is to look again.
    fn output(&mut self, push: &Arc<WirePush>, (tree_id, handle, run, cost): (&str, &str, &str, usize), now: Instant) -> bool {
        self.previous_agent = false;
        let full = self.frames > 0 && (self.frames >= OUTPUT_FRAMES || self.frame_bytes + cost > OUTPUT_BYTES);
        // (One the app left, or of another run than it asked for, was on its way here.)
        let Some(terminal) = self.terminals.iter_mut().find(|t| t.tree_id == tree_id && t.handle == handle && t.run == run) else { return false };
        // (After one let go, the rest are of no use to the app until it asks again.)
        if full || terminal.behind.is_some() {
            return terminal.let_go(push, now);
        }
        terminal.queued.push_back((push.clone(), cost));
        self.frames += 1;
        self.frame_bytes += cost;
        true
    }

    fn take_output(&mut self, now: Instant) -> Option<Arc<WirePush>> {
        for at in 0..self.terminals.len() {
            let at = (self.turn + at) % self.terminals.len();
            let terminal = &mut self.terminals[at];
            let push = terminal.first.take().or_else(|| {
                let (push, cost) = terminal.queued.pop_front()?;
                self.frames -= 1;
                self.frame_bytes -= cost;
                Some(push)
            });
            if let Some(push) = push.or_else(|| terminal.tell(now)) {
                self.turn = at + 1;
                return Some(push);
            }
        }
        None
    }

    fn count_frames(&mut self) {
        self.frames = self.terminals.iter().map(|t| t.queued.len()).sum();
        self.frame_bytes = self.terminals.iter().flat_map(|t| &t.queued).map(|(_, cost)| cost).sum();
    }
}

/// One channel's lanes, between those who push to it and the thread that writes it.
pub(super) struct Queue {
    pub wire: u32,
    pub scoped: bool,
    state: Mutex<State>,
    more: Condvar,
}

impl Queue {
    pub fn new(wire: u32, scoped: bool) -> Arc<Queue> {
        Arc::new(Queue { wire, scoped, state: Mutex::default(), more: Condvar::new() })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `push` queued, or a terminal's change let go. Refused where the control lane is full
    /// or nobody writes the channel any more: its app is to be let go, outside every lock.
    /// What [`Self::weighs`] is to be weighed next.
    pub fn push(&self, push: &Arc<WirePush>, now: Instant) -> Result<(), ()> {
        let mut state = self.state();
        if state.closed {
            return Err(());
        }
        let look = match change(&push.push).filter(|_| self.scoped) {
            Some(output) => state.output(push, output, now) && !state.output_paused(),
            None if state.control(push, self.scoped) => true,
            None => {
                state.end(BEHIND);
                return Err(());
            }
        };
        if look {
            self.look(&mut state);
        }
        Ok(())
    }

    /// Whether `push` counts here for what its line weighs.
    pub fn weighs(&self, push: &WirePush) -> bool {
        self.scoped && change(&push.push).is_none()
    }

    /// Counts `push`, queued before, for what its line weighs. That line is made here, once for
    /// all the apps that read it: megabytes for a project's pins, so no lock that others wait
    /// for may be held. Refused as [`Self::push`] refuses.
    ///
    /// (Weighed before it was queued, a list was overtaken by a newer and shorter one, and then
    /// took its place: what had been removed came back.)
    pub fn weigh(&self, push: &Arc<WirePush>) -> Result<(), ()> {
        if !self.weighs(push) {
            return Ok(());
        }
        let weight = push.line(self.wire, true).map_or(0, |line| line.len());
        let mut state = self.state();
        if !state.weigh(push, weight) {
            state.end(BEHIND);
            return Err(());
        }
        Ok(())
    }

    /// The writer, if it sleeps, looks for what to write.
    fn look(&self, state: &mut State) {
        if state.asleep {
            state.asleep = false;
            self.more.notify_one();
        }
    }

    /// The next push to write, if one is due.
    pub fn take(&self, now: Instant) -> Option<Arc<WirePush>> {
        let mut state = self.state();
        let push = match state.control.pop_front() {
            Some((push, cost)) => {
                let held = if self.scoped && whole_list(&push.push).is_some() { &mut state.list_bytes } else { &mut state.control_bytes };
                *held -= cost;
                push
            }
            None if state.output_paused() => return None,
            None => state.take_output(now)?,
        };
        state.writing = true;
        Some(push)
    }

    /// Count a line before writing it. The peer may reply before the
    /// writer gets another turn.
    pub fn sending(&self, bytes: usize) {
        let mut state = self.state();
        state.sent = state.sent.saturating_add(bytes as u64);
    }

    pub fn received(&self, bytes: u64) {
        let mut state = self.state();
        if bytes <= state.received || bytes > state.sent {
            return;
        }
        let paused = state.output_paused();
        state.received = bytes;
        if paused && !state.output_paused() {
            self.look(&mut state);
        }
    }

    /// All that was taken is written. Those that wait for the channel to be idle go on,
    /// where it is.
    pub fn written(&self) {
        let waiters = {
            let mut state = self.state();
            state.writing = false;
            state.idle()
        };
        wake(waiters);
    }

    /// Sleeps till a push is due: false where none will be.
    pub fn wait(&self) -> bool {
        let mut state = self.state();
        loop {
            if state.ready() {
                return true;
            }
            if state.over || state.closed {
                return false;
            }
            let due = if state.output_paused() { None } else { state.terminals.iter().filter_map(Terminal::due).min() };
            let left = due.map(|due| due.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return true;
            }
            state.asleep = true;
            state = match left {
                Some(left) => self.more.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0,
                None => self.more.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
            state.asleep = false;
        }
    }

    /// Whether something is still to be written: `then` is called once nothing is.
    pub fn defer(&self, then: &Arc<OnDrain>) -> bool {
        let mut state = self.state();
        if !state.busy() {
            return false;
        }
        let then = Arc::downgrade(then);
        state.waiters.retain(|w| w.strong_count() != 0);
        if !state.waiters.iter().any(|w| w.ptr_eq(&then)) {
            state.waiters.push(then);
        }
        true
    }

    /// The app asks for the screen of a terminal's run `run`, read after this: its changes
    /// are queued again from here. (Each let go was numbered before this, so the screen has
    /// it.)
    pub fn asked(&self, tree_id: &str, handle: &str, run: &str, now: Instant) {
        self.change_terminals(|terminals| match terminals.iter_mut().find(|t| t.tree_id == tree_id && t.handle == handle) {
            Some(terminal) => terminal.ask(run, now),
            None => terminals.push(Terminal::new(tree_id, handle, run, now)),
        });
    }

    /// The app shows this terminal no longer: what waits of it goes, and so does what is still
    /// on its way here.
    pub fn left(&self, tree_id: &str, handle: &str) {
        self.change_terminals(|terminals| terminals.retain(|t| t.tree_id != tree_id || t.handle != handle));
    }

    /// Terminals changed, and what waited of them with it: nothing may be left to write, and
    /// nobody would say so to those that wait for that; or something may, with the writer
    /// asleep.
    fn change_terminals(&self, work: impl FnOnce(&mut Vec<Terminal>)) {
        let waiters = {
            let mut state = self.state();
            work(&mut state.terminals);
            state.count_frames();
            if state.ready() {
                self.look(&mut state);
            }
            state.idle()
        };
        wake(waiters);
    }

    /// Why the channel ends, the first told.
    pub fn end(&self, why: impl Into<String>) {
        self.state().end(why);
    }

    pub fn ended(&self) -> Option<Ended> {
        self.state().ended.clone()
    }
}

fn wake(waiters: Vec<Weak<OnDrain>>) {
    for then in waiters.iter().filter_map(Weak::upgrade) {
        then();
    }
}

/// Where a channel is pushed to. With the last let go, its writer writes what is queued and
/// ends.
pub(crate) struct Inlet(pub(super) Arc<Queue>);

impl Drop for Inlet {
    fn drop(&mut self) {
        self.0.state().over = true;
        self.0.more.notify_one();
    }
}

/// The thread that writes a channel holds this. However it ends, or where it never began,
/// what is queued goes and those that wait on it are let on.
pub(super) struct Writer(pub Arc<Queue>);

impl Drop for Writer {
    fn drop(&mut self) {
        let (gone, waiters) = {
            let mut state = self.0.state();
            state.closed = true;
            (state.control_bytes, state.list_bytes, state.frames, state.frame_bytes) = (0, 0, 0, 0);
            ((std::mem::take(&mut state.control), std::mem::take(&mut state.terminals)), std::mem::take(&mut state.waiters))
        };
        drop(gone);
        wake(waiters);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::WIRE_LEVEL;

    /// Change `seq` of `handle`'s run `run`, of `bytes` bytes.
    fn wrote(handle: &str, run: &str, seq: u64, bytes: usize) -> Arc<WirePush> {
        Arc::new(WirePush::new(ServerPush::PtyOutput { tree_id: "t".into(), handle: handle.into(), bytes: vec![0; bytes], pty_id: Some(run.into()), seq: Some(seq) }))
    }

    fn numbers(queue: &Queue, now: Instant) -> Vec<u64> {
        std::iter::from_fn(|| queue.take(now)).filter_map(|push| if let ServerPush::PtyOutput { seq, .. } = push.push { seq } else { None }).collect()
    }

    /// `push` queued and weighed, as a sender does.
    fn send(queue: &Queue, push: &Arc<WirePush>, now: Instant) -> Result<(), ()> {
        queue.push(push, now)?;
        queue.weigh(push)
    }

    /// How many asks [`follow`] makes, and after how many of them half the screens are shown:
    /// the first ones measure the answers.
    const ASKS: usize = 40;
    const LEARNT: usize = 8;

    /// Follows a terminal as an app from before issue #246 does: a screen with a change missing
    /// after it is thrown away, and asked for again. Ask `n` is answered after `answer(n)`
    /// milliseconds. The terminal writes without end, faster than the link, or in `bursts`:
    /// more than the lane holds at once, each so long after an ask. For each of [`ASKS`] asks,
    /// known once the app asks again: whether its screen was shown, and how long after its
    /// burst the app was told that it missed something.
    fn follow(answer: impl Fn(usize) -> u64, bursts: &[u64]) -> Vec<(bool, u64)> {
        const TICK: u64 = 50;
        // (No ask is further from the next than the longest wait and the longest quiet.)
        let ticks = ASKS as u64 * 90_000 / TICK;
        let queue = Queue::new(WIRE_LEVEL, true);
        let start = Instant::now();
        queue.asked("t", "a", "p", start);
        // (`at` is the last change shown, and `seen` the newest that has come, or that the
        // answer to come holds.)
        let (mut written, mut at, mut seen, mut asked) = (0, 0, 0, 0);
        // (When the burst after the last ask came, and the gap was seen.)
        let (mut burst, mut told) = (None, None);
        // (When the answer comes, and the last change its screen holds.)
        let mut coming = Some((answer(0), 0));
        let mut shown = false;
        let mut kept: Vec<u64> = Vec::new();
        let mut asks: Vec<(bool, u64)> = Vec::new();
        for ms in (1..=ticks).map(|tick| tick * TICK) {
            let now = start + Duration::from_millis(ms);
            let due = bursts.get(asks.len() % bursts.len().max(1)).is_none_or(|after| burst.is_none() && ms >= asked + after);
            if due {
                for _ in 0..if burst.is_none() { 6 } else { 1 } {
                    written += 1;
                    queue.push(&wrote("a", "p", written, 1 << 20), now).unwrap();
                }
                burst = burst.or(Some(ms));
            }
            assert!(queue.state().frame_bytes <= OUTPUT_BYTES, "a flood is queued without bound");
            let mut ask = false;
            for push in std::iter::from_fn(|| queue.take(now)).take(3) {
                let ServerPush::PtyOutput { seq: Some(seq), .. } = push.push else { panic!() };
                if seq > seen + 1 {
                    told = told.or(Some(ms));
                }
                seen = seen.max(seq);
                if coming.is_some() {
                    kept.push(seq);
                } else if seq == at + 1 {
                    at = seq;
                } else if seq > at {
                    ask = true;
                }
            }
            if let Some((_, holds)) = coming.filter(|(comes, _)| *comes <= ms) {
                coming = None;
                at = holds;
                let after = kept.drain(..).filter(|seq| *seq > holds).collect::<Vec<_>>();
                shown = after.iter().zip(holds + 1..).all(|(seq, next)| *seq == next);
                at += if shown { after.len() as u64 } else { 0 };
                ask |= !shown;
            }
            if ask {
                let (Some(fell), Some(was_told)) = (burst, told) else { panic!("asked again with nothing missing") };
                asks.push((shown, was_told - fell));
                if asks.len() == ASKS {
                    return asks;
                }
                queue.asked("t", "a", "p", now);
                coming = Some((ms + answer(asks.len()), written));
                (shown, seen, asked, burst, told) = (false, written, ms, None, None);
            }
        }
        panic!("bursts {bursts:?}: after ask {} the app missed changes and was never told", asks.len());
    }

    /// A terminal that writes more than its viewer's link carries, without end or in bursts
    /// that come at any time after an ask, the same time after each or not, with answers that
    /// take from no time to the 35 seconds an app waits for one over SSH: once the first few
    /// have measured the link, half the screens asked for are shown. (Told each 200 ms, or
    /// after a wait counted from when the app fell behind, it threw every screen away. So it
    /// did where each burst came a little before the answer, 7.9 s into 10: the wait grew no
    /// longer than 9.5 s.)
    #[test]
    fn a_terminal_that_outruns_a_slow_link_still_shows_half_the_screens_asked_for() {
        const TIMES: [u64; 8] = [0, 2000, 4000, 5900, 7900, 9500, 9750, 11_000];
        let flood = [0, 500, 1500, 3300, 9000, 11_000, 20_000, 35_000].map(|answer| (answer, vec![]));
        let bursts = TIMES.iter().flat_map(|a| TIMES.iter().map(|b| (10_000, vec![*a, *b])));
        // At 9800 the first gap and the reply arrive together. Repeating
        // that exact delay leaves the old viewer with no usable screen.
        let more = [(10_000, vec![9800]), (10_000, vec![7000, 0, 2000]), (35_000, vec![20_000, 0]), (35_000, vec![27_000])];
        for (answer, bursts) in flood.into_iter().chain(bursts).chain(more) {
            let asks = follow(|_| answer, &bursts);
            let shown = asks[LEARNT..].iter().filter(|(shown, _)| *shown).count();
            assert!(shown * 2 >= ASKS - LEARNT, "answers in {answer} ms, bursts {bursts:?}: only {shown} of the last {} screens were shown", ASKS - LEARNT);
        }
    }

    /// Over a link that answers at once, a terminal that has written in step for half a minute
    /// and then outruns it is asked for again within two seconds. After a time when answers
    /// were slow it is so again once three more asks have gone by the old measure, whenever its
    /// bursts come. (Taken for the time an answer needs, that half minute left the pane half a
    /// minute old. With each burst 20 s after an ask, a link that was quick again was never
    /// found to be, and each pane was 5 s old.)
    #[test]
    fn a_terminal_long_in_step_is_not_left_old_over_a_quick_link() {
        for bursts in [&[20_000][..], &[30_000, 0], &[0, 30_000], &[0], &[30_000, 0, 5000]] {
            for (slow_asks, slow) in [(0, 0), (10, 10_000), (10, 35_000)] {
                let asks = follow(|n| if n < slow_asks { slow } else { 100 }, bursts);
                let settled = if slow_asks == 0 { 0 } else { slow_asks + usize::from(HELD_ASKS) };
                let longest = asks[settled..].iter().map(|(_, wait)| *wait).max().unwrap();
                assert!(longest <= 2000, "bursts {bursts:?}, {slow_asks} answers of {slow} ms before: the app was told {longest} ms after it fell behind");
            }
        }
    }

    /// An app whose answer took 35 seconds, and that then followed its terminal in step for
    /// minutes, is told at once when it next falls behind, also where it asked again just
    /// before (its row pressed). So is one that asks for the terminal's next run, however soon.
    /// (The old measure held each for up to 45 seconds.)
    #[test]
    fn how_slow_answers_were_is_forgotten_after_a_quiet_time_and_with_the_run() {
        for (run, quiet, asks) in [("p", 300, false), ("p", 300, true), ("q", 0, true)] {
            let queue = Queue::new(WIRE_LEVEL, true);
            let start = Instant::now();
            let flood = |run: &str, from: u64, now: Instant| {
                for seq in from..from + 6 {
                    queue.push(&wrote("a", run, seq, 1 << 20), now).unwrap();
                }
                numbers(&queue, now + HOLD_LEAST).last() == Some(&(from + 5))
            };
            queue.asked("t", "a", "p", start);
            assert!(flood("p", 1, start));
            let slow = start + Duration::from_secs(35);
            queue.asked("t", "a", "p", slow);
            queue.push(&wrote("a", "p", 7, 10), slow).unwrap();
            assert_eq!(numbers(&queue, slow), [7]);
            let later = slow + Duration::from_secs(quiet);
            if asks {
                queue.asked("t", "a", run, later);
            }
            assert!(flood(run, 8, later), "run {run}, {quiet} s in step, asked again {asks}: the app still waits to be told that it fell behind");
        }
    }

    #[test]
    fn reselecting_a_quiet_terminal_does_not_make_the_next_gap_wait() {
        let queue = Queue::new(WIRE_LEVEL, true);
        let start = Instant::now();
        // The app already had the newest output in its screen. It had no reason
        // to ask again until the person returned to this terminal.
        for (now, first) in [(start, 1), (start + Duration::from_secs(300), 7)] {
            queue.asked("t", "a", "p", now);
            for seq in first..first + 6 {
                queue.push(&wrote("a", "p", seq, 1 << 20), now).unwrap();
            }
            assert_eq!(numbers(&queue, now + HOLD_LEAST).last(), Some(&(first + 5)));
        }
    }

    /// An app that asks again for a terminal it is in step with (its row pressed again) is
    /// sent all that was queued for it: gone, that would have shown as a gap. An app behind
    /// on it is sent the newest change let go in place of what was queued, so that a refused
    /// answer leaves it asking again. A terminal started again is followed from its new run
    /// alone, and one the app left is not: a change of the run before, or of the terminal
    /// left, that was already on its way had the app ask again, its input held meanwhile.
    #[test]
    fn what_waits_when_an_app_asks_for_a_terminal() {
        let now = Instant::now();
        let later = now + HOLD_MOST;
        let queue = Queue::new(WIRE_LEVEL, true);
        queue.asked("t", "a", "p1", now);
        for seq in 1..=3 {
            queue.push(&wrote("a", "p1", seq, 10), now).unwrap();
        }
        queue.asked("t", "a", "p1", now);
        assert_eq!(numbers(&queue, later), [1, 2, 3]);

        for seq in 4..=9 {
            queue.push(&wrote("a", "p1", seq, 1 << 20), now).unwrap();
        }
        queue.asked("t", "a", "p1", now);
        queue.push(&wrote("a", "p1", 10, 10), now).unwrap();
        assert_eq!(numbers(&queue, later), [9, 10]);

        for seq in 11..=20 {
            queue.push(&wrote("a", "p1", seq, 1 << 20), now).unwrap();
        }
        queue.asked("t", "a", "p2", now);
        queue.push(&wrote("a", "p1", 21, 10), now).unwrap();
        queue.push(&wrote("a", "p2", 1, 10), now).unwrap();
        assert_eq!(numbers(&queue, later), [1]);
        queue.left("t", "a");
        queue.push(&wrote("a", "p2", 2, 10), now).unwrap();
        assert_eq!(numbers(&queue, later), [0; 0]);
    }

    /// The most that waits is the most for all the terminals an app shows, however often it
    /// asks for one while another has filled the lane; and the one asked for still has its
    /// newest change, in case its answer is refused. That is one change for each terminal
    /// beside the lane: a newer one let go takes its place. (Each ask put one more in the lane,
    /// and the one from before the ask was kept beside the one from after it.)
    #[test]
    fn asking_for_one_terminal_queues_no_more_than_there_is_room_for() {
        let now = Instant::now();
        for (bytes, more) in [(1 << 20, false), (10, false), (10, true)] {
            let queue = Queue::new(WIRE_LEVEL, true);
            let quiet: Vec<String> = (0..20).map(|n| format!("quiet-{n}")).collect();
            for handle in quiet.iter().map(String::as_str).chain(["busy"]) {
                queue.asked("t", handle, "p", now);
            }
            for seq in 1..=OUTPUT_FRAMES as u64 {
                queue.push(&wrote("busy", "p", seq, bytes), now).unwrap();
            }
            for handle in &quiet {
                let before = wrote(handle, "p", 7, bytes);
                queue.push(&before, now).unwrap();
                queue.asked("t", handle, "p", now);
                if more {
                    queue.push(&wrote(handle, "p", 8, bytes), now).unwrap();
                    assert_eq!(Arc::strong_count(&before), 1, "two changes of one terminal are kept beside the lane");
                }
                let state = queue.state();
                assert!(state.frames <= OUTPUT_FRAMES && state.frame_bytes <= OUTPUT_BYTES, "{} changes of {} bytes wait", state.frames, state.frame_bytes);
            }
            let when = if more { now + HOLD_LEAST } else { now };
            let told = std::iter::from_fn(|| queue.take(when)).filter(|push| matches!(&push.push, ServerPush::PtyOutput { handle, .. } if handle.starts_with("quiet"))).count();
            assert_eq!(told, quiet.len(), "a terminal asked for again was told nothing");
        }
    }

    /// A preview waits for the channel to be idle, and goes on where the app leaves the
    /// terminal whose output it waited for, or asks for its next run: nothing is written then
    /// that would say so. (The preview waited for as long as nothing else was said.)
    #[test]
    fn a_preview_goes_on_once_what_it_waited_for_is_dropped() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let now = Instant::now();
        for leaves in [true, false] {
            let queue = Queue::new(WIRE_LEVEL, true);
            let woken = Arc::new(AtomicUsize::new(0));
            let count = woken.clone();
            let then: Arc<OnDrain> = Arc::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            });
            queue.asked("t", "a", "p1", now);
            queue.push(&wrote("a", "p1", 1, 10), now).unwrap();
            assert!(queue.defer(&then));
            if leaves {
                queue.left("t", "a");
            } else {
                queue.asked("t", "a", "p2", now);
            }
            assert_eq!(woken.load(Ordering::Relaxed), 1, "leaves {leaves}: the preview still waits, and nothing is to be written");
        }
    }

    #[test]
    fn samples_share_one_slot_only_until_a_transition_or_terminal_change() {
        use olo_armada_proto::{AgentState, CliKind};
        let sample = |n, state| {
            let view = serde_json::from_value(serde_json::json!({
                "agent_id": "a", "tree_id": "t", "handle": "lead", "cli": CliKind::Codex,
                "state": state, "updated_at": 42, "view_order": n, "resources": {"rss_bytes": n},
                "last_message": "x".repeat(4096), "cwd": ".",
            })).unwrap();
            Arc::new(WirePush::new(ServerPush::AgentUpdated(view)))
        };
        let queue = Queue::new(WIRE_LEVEL, true);
        let now = Instant::now();
        let first = sample(1, AgentState::Idle);
        queue.push(&first, now).unwrap();
        for n in 2..=2048 {
            send(&queue, &sample(n, AgentState::Idle), now).unwrap();
        }
        queue.weigh(&first).unwrap();
        assert_eq!(queue.state().control.len(), 1);
        send(&queue, &sample(2049, AgentState::Working), now).unwrap();
        send(&queue, &wrote("lead", "run", 1, 5), now).unwrap();
        send(&queue, &sample(2050, AgentState::Working), now).unwrap();
        send(&queue, &sample(2048, AgentState::Working), now).unwrap();
        let seen: Vec<_> = std::iter::from_fn(|| queue.take(now)).filter_map(|p| match &p.push {
            ServerPush::AgentUpdated(a) => Some(a.view_order),
            _ => None,
        }).collect();
        assert_eq!(seen, [2048, 2049, 2050, 2048]);
        assert_eq!(queue.state().control_bytes, 0);
    }

    fn pins(tree: &str, bytes: usize) -> Arc<WirePush> {
        let pin = serde_json::from_value(serde_json::json!({
            "tree_id": tree, "name": "status", "title": "Status", "owner": "lead",
            "data": "r".repeat(bytes), "created_at": 0, "updated_at": 0, "data_updated_at": 0,
        }));
        Arc::new(WirePush::new(ServerPush::PinsUpdated { tree_id: tree.into(), pins: vec![pin.unwrap()], bands: Vec::new() }))
    }

    /// A project whose pins are more than the rest of the control lane holds, told beside the
    /// host's other news in either order: its app stays. So does one whose writer has the pins
    /// before they are weighed, each time. One that takes nothing at all is still let go
    /// before such lists use up the host's memory.
    #[test]
    fn a_projects_large_pins_leave_room_for_the_rest_and_have_a_most_of_their_own() {
        let now = Instant::now();
        let large = CONTROL_BYTES + (1 << 20);
        let most = LISTS_BYTES / large + 1;
        let news = Arc::new(WirePush::new(ServerPush::SlotsChanged));
        let queue = Queue::new(WIRE_LEVEL, true);
        for push in [&pins("a", large), &news, &pins("a", large), &news] {
            assert!(send(&queue, push, now).is_ok(), "a project's pins put its app out");
        }
        while queue.take(now).is_some() {}
        for _ in 0..=most {
            let pins = pins("a", large);
            queue.push(&pins, now).unwrap();
            assert!(queue.take(now).is_some());
            assert!(queue.weigh(&pins).is_ok(), "pins already written count as waiting");
        }
        let taken = (0..=most).take_while(|n| send(&queue, &pins(&format!("b-{n}"), large), now).is_ok()).count();
        assert!(taken > 1 && taken <= most, "{taken} projects' pins of {large} bytes wait");
    }

    /// An app from before scoped terminals is let go at as many pushes as ever, however large:
    /// a project's pins count as one.
    #[test]
    fn an_older_apps_lane_counts_pushes_and_not_their_size() {
        let now = Instant::now();
        let queue = Queue::new(WIRE_LEVEL, false);
        let news = Arc::new(WirePush::new(ServerPush::SlotsChanged));
        assert!(send(&queue, &pins("a", CONTROL_BYTES + (1 << 20)), now).is_ok());
        let more = (0..=PUSH_QUEUE_CAP).take_while(|_| send(&queue, &news, now).is_ok()).count();
        assert_eq!(more + 1, PUSH_QUEUE_CAP);
    }

    /// An inventory of screens that lacks a source is told beside the one before it, which
    /// may have had that source whole. (Told alone, a screen removed in the first stayed
    /// listed in the app till the next whole list.)
    #[test]
    fn a_screen_list_that_lacks_a_source_does_not_take_the_place_of_one_that_has_it() {
        let now = Instant::now();
        let queue = Queue::new(WIRE_LEVEL, true);
        for (revision, complete, account_complete) in [(1, true, true), (2, true, true), (3, false, true), (4, false, false)] {
            let inventory = olo_armada_proto::ScreenInventory { revision: Some(revision), complete, account_complete, ..Default::default() };
            send(&queue, &Arc::new(WirePush::new(ServerPush::ScreenInventoryUpdated(inventory))), now).unwrap();
        }
        let told: Vec<_> = std::iter::from_fn(|| queue.take(now)).filter_map(|push| if let ServerPush::ScreenInventoryUpdated(i) = &push.push { i.revision } else { None }).collect();
        assert_eq!(told, [2, 3, 4]);
    }

    /// A quiet terminal's one change, let go because another terminal filled the lane, comes
    /// late and in its place: nothing is missing, and its next change follows it. (Kept
    /// waiting for an ask the app had no reason to make, the terminal lagged for good.)
    #[test]
    fn one_change_let_go_is_told_late_and_needs_no_screen() {
        let now = Instant::now();
        let queue = Queue::new(WIRE_LEVEL, true);
        queue.asked("t", "busy", "b", now);
        queue.asked("t", "quiet", "q", now);
        for seq in 1..=4 {
            queue.push(&wrote("busy", "b", seq, 1 << 20), now).unwrap();
        }
        queue.push(&wrote("quiet", "q", 71, 10), now).unwrap();
        assert_eq!(numbers(&queue, now), [1, 2, 3, 4]);
        let due = now + HOLD_LEAST;
        assert_eq!(numbers(&queue, due), [71]);
        queue.push(&wrote("quiet", "q", 72, 10), due).unwrap();
        assert_eq!(numbers(&queue, due), [72]);
    }

    /// The last a program wrote before it ended still comes after the word that it ended:
    /// the app doesn't ask again for a run it knows is over.
    #[test]
    fn a_programs_last_output_outlives_its_end() {
        let now = Instant::now();
        let queue = Queue::new(WIRE_LEVEL, true);
        queue.asked("t", "a", "p", now);
        for seq in 1..=6 {
            queue.push(&wrote("a", "p", seq, 1 << 20), now).unwrap();
        }
        queue.push(&Arc::new(WirePush::new(ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: Some("p".into()) })), now).unwrap();
        assert!(matches!(queue.take(now).unwrap().push, ServerPush::PtyExited { .. }), "the end waited behind the output");
        assert_eq!(numbers(&queue, now + HOLD_LEAST), [1, 2, 3, 4, 6]);
    }
}
