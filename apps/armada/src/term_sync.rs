//! The window's copy of an agent's terminal (or a job's, in the Jobs view), kept the host's:
//! what the host pushes of its screen is numbered (each write of its program, each change of
//! its size or of the lines it keeps, `seq`), and so is the snapshot an attach answers with
//! (the number of the last change it holds). The copy loads the snapshot, applies what was
//! pushed after it in order, and asks for the snapshot again where a number is missing. It
//! shows what it has till then, a snapshot with a change missing after it too: over a link
//! that brings changes faster than a snapshot, each one had some missing (issue #246).
//! (Unnumbered, output pushed between the host's snapshot and the app's load of it was lost,
//! output the app had before it was applied twice, and a size another window set was never
//! the copy's: a program drawing only what changed left the picture wrong until a resize had
//! it draw everything, request 56.)
//!
//! One attach is asked at a time (one asked meanwhile is asked when it is answered), and
//! only the latest asked is loaded: an older answer, come late, is passed over. A daemon
//! that doesn't number what it pushes is followed as before, its output written as it
//! comes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use olo_rex_vt::GhosttyTerminal;

/// Only the current attach owns the decoded screen. Older workers can
/// finish their RPC but cannot queue terminals behind a busy window.
type Ready = Mutex<Option<GhosttyTerminal>>;

pub(super) struct Decode {
    one: Arc<Mutex<()>>,
    ready: Weak<Ready>,
}

impl Decode {
    pub fn answer(self, pty_id: String, seq: Option<u64>, bytes: Vec<u8>, grid: (u16, u16)) -> crate::AttachAnswer {
        use crate::AttachAnswer;
        if pty_id.is_empty() || bytes.len() > olo_rex_vt::MAX_SNAPSHOT_BYTES {
            return AttachAnswer::Refused;
        }
        // Only workers take this lock. At most one can expand history
        // pages while the person switches agents.
        let _guard = self.one.lock().unwrap();
        if self.ready.strong_count() == 0 {
            return AttachAnswer::Failed;
        }
        let terminal = if bytes.starts_with(b"GHOSTSNP") {
            let Ok(Some(mut decoded)) = olo_rex_vt::try_decode_snapshot_prefix(&bytes, true, None) else {
                return AttachAnswer::Refused;
            };
            decoded.terminal.vt_write(&bytes[decoded.consumed..]);
            decoded.terminal
        } else {
            // ANSI cursor positions and line breaks depend on the grid
            // the host used when it recorded this replay.
            let Ok(mut terminal) = GhosttyTerminal::new(grid.0.max(8), grid.1.max(1)) else {
                return AttachAnswer::Refused;
            };
            terminal.vt_write(&bytes);
            terminal
        };
        self.publish(pty_id, seq, terminal)
    }

    pub fn publish(&self, pty_id: String, seq: Option<u64>, terminal: GhosttyTerminal) -> crate::AttachAnswer {
        use crate::AttachAnswer;
        let Some(slot) = self.ready.upgrade() else { return AttachAnswer::Failed };
        *slot.lock().unwrap() = Some(terminal);
        // The reply carries the position. The window takes the matching
        // terminal from the slot only if it needs to load that position.
        AttachAnswer::Snapshot { pty_id, seq, bytes: Vec::new() }
    }
}

/// Keep the first change and the newest changes while the snapshot is in flight.
/// If the snapshot leaves a gap, request another after showing the contiguous part.
pub const KEPT_MOST: usize = 8 << 20;

/// Where the copy of a run stands that is gone from its host: past any change that still
/// comes of it.
const GONE: u64 = u64::MAX;

/// A change of the host's screen, as pushed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// What its program wrote.
    Out(Vec<u8>),
    /// Its size, columns and rows.
    Size(u16, u16),
    /// How many lines of history it keeps from here.
    Lines(u32),
}

impl Change {
    fn cost(&self, pty: &str) -> usize {
        // A stream of tiny writes or resizes has a cost even without payload.
        size_of::<(String, u64, Self)>() + pty.len() + match self {
            Change::Out(bytes) => bytes.capacity(),
            Change::Size(..) | Change::Lines(_) => 0,
        }
    }
}

/// What an attach was answered with.
#[derive(Debug)]
pub enum Answer {
    /// The terminal's snapshot, and the number of the last change it holds (none from a
    /// daemon that doesn't number them).
    Snapshot { pty_id: String, seq: Option<u64>, bytes: Vec<u8> },
    /// Refused: its program in the middle of a sequence a second and more.
    Refused,
    /// Anything else (no answer, the agent not running): nothing to load.
    Failed,
}

/// What the window does to the copy, in this order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Do {
    /// Load this snapshot, at the host's size (`numbered`: from a daemon that numbers its
    /// changes, whose size the copy follows from here).
    Load { bytes: Vec<u8>, numbered: bool },
    /// Apply this change.
    Apply(Change),
    /// Ask the host for the terminal's snapshot (attach), as ask number `n`.
    Attach(u64),
}

/// Two local hosts can share a label and address, and the same
/// endpoint can be reopened under a different account.
#[derive(PartialEq, Eq)]
struct Owner {
    host: String,
    socket: Option<std::path::PathBuf>,
    viewer: Option<olo_armada_proto::UserIdentity>,
    agent_id: String,
}

/// Where the copy of the terminal shown stands with its host.
#[derive(Default)]
pub struct TermSync {
    /// Input already on the way to the writer shares this flag. A
    /// permission failure revokes it even if a later attach succeeds.
    revoked: Arc<AtomicBool>,
    decoding: Arc<Mutex<()>>,
    ready: Option<Arc<Ready>>,
    // A subsequent explicit refresh can fill missing history even if
    // the live sequence has not changed. Never rewind a newer screen.
    pub(super) partial_history: bool,
    /// The agent shown (tree, handle).
    shown: Option<(String, String)>,
    /// Handles can be reused, and two hosts can have the same project.
    agent: Option<Owner>,
    /// The run whose screen the agent pane still shows, even during recovery.
    screen: Option<String>,
    /// The last change of `screen` shown, where one after it is missing.
    reached: u64,
    /// The run of `screen` once its host said that it ended: its last screen stays, and
    /// nothing typed is sent to it. (Kept here for as long as that is shown: the window
    /// remembers only so many ended runs.)
    ended: Option<String>,
    /// Asks made, and the one waiting for its answer.
    asks: u64,
    asked: Option<u64>,
    /// The host sent a numbered change after we asked for the pending snapshot.
    pushed_while_asking: bool,
    /// Asked again while one was waiting: asked when that one is answered.
    again: bool,
    /// The terminal the copy is of and the number of the last change it holds: none till a
    /// numbered snapshot of it is loaded, or where one is missing.
    at: Option<(String, u64)>,
    /// Older hosts send a snapshot without a sequence number.
    unnumbered: Option<String>,
    /// Changes with no base yet. A copy in step never needs a replay buffer.
    kept: VecDeque<(String, u64, Change)>,
    kept_bytes: usize,
    /// These changes predate the request, including the gap that prompted it.
    before_ask: usize,
    /// A new base must cover the changes we can no longer replay.
    let_go: Option<(String, u64)>,
    /// The last attach was refused (its program in the middle of a sequence): asked again
    /// at the terminal's next push.
    refused: bool,
}

impl TermSync {
    /// The agent shown now: whether it is another, whose copy is to be emptied (what was
    /// known of the last one holds nothing for it).
    pub fn show(&mut self, who: Option<(String, String)>) -> bool {
        if self.shown == who {
            return false;
        }
        *self = TermSync { decoding: self.decoding.clone(), shown: who, asks: self.asks, ..TermSync::default() };
        true
    }

    pub fn denied(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub fn input(&self) -> Arc<AtomicBool> {
        self.revoked.clone()
    }

    pub fn deny(&mut self) {
        self.revoked.store(true, Ordering::Release);
        self.connected_again();
        self.screen = None;
    }

    pub fn decoder(&mut self) -> Decode {
        let slot = self.ready.insert(Arc::default());
        Decode { one: self.decoding.clone(), ready: Arc::downgrade(slot) }
    }

    pub fn take_ready(&mut self) -> Option<GhosttyTerminal> {
        self.ready.take()?.lock().unwrap().take()
    }

    pub fn show_agent(&mut self, host: String, conn: Option<&crate::transport::ArmadaConn>, agent: &olo_armada_proto::AgentView) -> bool {
        let socket = match conn {
            #[cfg(unix)]
            Some(crate::transport::ArmadaConn::LocalUnix { sock_path, .. }) => Some(sock_path.clone()),
            _ => None,
        };
        let owner = Owner { host, socket, viewer: conn.map(|c| c.user().clone()), agent_id: agent.agent_id.clone() };
        // (A stopped agent is listed with no run: the last one's screen stays. One that starts
        // has none yet either, and is another.)
        let another_run = self.screen.is_some() && self.screen != agent.pty_id && (agent.pty_id.is_some() || agent.state.is_live());
        if self.agent.as_ref() != Some(&owner) || another_run {
            self.show(None);
        }
        let changed = self.show(Some((agent.tree_id.clone(), agent.handle.clone())));
        self.agent = Some(owner);
        changed
    }

    pub fn numbered_pty(&self) -> Option<&str> {
        self.at.as_ref().map(|(pty, _)| pty.as_str())
    }

    /// The connection made again: nothing it was asked or told holds. (The copy shown stays
    /// till the snapshot asked over the new connection is loaded.)
    pub fn connected_again(&mut self) {
        *self = TermSync {
            revoked: self.revoked.clone(),
            decoding: self.decoding.clone(),
            shown: self.shown.take(),
            agent: self.agent.take(),
            screen: self.screen.take(),
            ended: self.ended.take(),
            asks: self.asks,
            ..TermSync::default()
        };
    }

    /// Ask for the snapshot: the ask's number, or none where one is waiting (asked again
    /// when it is answered).
    pub fn ask(&mut self) -> Option<u64> {
        if self.asked.is_some() {
            self.again = true;
            return None;
        }
        self.asks += 1;
        self.asked = Some(self.asks);
        self.pushed_while_asking = false;
        self.before_ask = self.kept.len();
        Some(self.asks)
    }

    pub fn shown(&self) -> Option<(&str, &str)> {
        self.shown.as_ref().map(|(tree, handle)| (tree.as_str(), handle.as_str()))
    }

    pub fn screen_pty(&self) -> Option<&str> {
        self.screen.as_deref()
    }

    /// The run the copy is a whole one of, also once that run has ended.
    pub fn attached_pty(&self) -> Option<&str> {
        self.numbered_pty().or(self.unnumbered.as_deref())
    }

    /// The run what is typed goes to: the one attached, till it ends.
    pub fn input_pty(&self) -> Option<&str> {
        self.attached_pty().filter(|_| !self.over())
    }

    pub fn attached_to(&self, pty: &str) -> bool {
        self.input_pty() == Some(pty)
    }

    /// The host said that the run shown has ended.
    pub fn end(&mut self) {
        self.ended = self.screen.clone();
    }

    pub fn over(&self) -> bool {
        self.ended.is_some() && self.ended == self.screen
    }

    /// A notice has replaced the terminal. No later write can build on it.
    pub fn notice(&mut self) {
        self.at = None;
        self.unnumbered = None;
        self.screen = None;
        self.refused = false;
        self.clear_kept();
    }

    /// Changes on every attach, even when the same agent comes back.
    pub fn attachment(&self) -> u64 {
        self.asks
    }

    /// Whether an attach is asked and not answered yet.
    pub fn waiting(&self) -> bool {
        self.asked.is_some()
    }

    /// Whether ask `n` is the one waiting for its answer.
    pub fn asking(&self, n: u64) -> bool {
        self.asked == Some(n)
    }

    /// The run whose last screen is shown while a change of it is missing.
    pub fn missed(&self) -> Option<&str> {
        let (pty, _) = self.let_go.as_ref()?;
        self.screen_pty().filter(|shown| shown == pty)
    }

    /// That run is gone from its host, and what was missed with it: its last screen stays as
    /// it is, and nothing that still comes of it is written there.
    pub fn gone(&mut self) -> Option<String> {
        let run = self.missed()?.to_owned();
        self.clear_kept();
        self.refused = false;
        self.at = Some((run.clone(), GONE));
        self.end();
        Some(run)
    }

    /// Whether the last attach was refused, and none is asked since.
    pub fn refused(&self) -> bool {
        self.refused && self.asked.is_none()
    }

    /// Ask `n` answered: what the window does. Where the run has `ended` (the answer says
    /// so, or the record of its agent or job), the answer is its last screen, and an ask made
    /// while this one was out isn't made again. (Made, it was answered that the run has no
    /// terminal, and those words took the last screen's place.) A change missing after the
    /// answer has it asked for once more all the same. What the answer holds is shown
    /// meanwhile, up to the missing change: nothing after it is ever written there, and
    /// nothing typed is sent, till the copy is whole.
    pub fn answered(&mut self, n: u64, answer: Answer, ended: bool) -> Vec<Do> {
        if self.asked != Some(n) {
            return Vec::new();
        }
        self.asked = None;
        let mut again = std::mem::take(&mut self.again) && !ended;
        let mut out = Vec::new();
        match answer {
            // An unnumbered reply cannot confirm a numbered stream,
            // including one waiting for a missing change.
            Answer::Snapshot { seq: None, .. } if self.at.is_some() || self.let_go.is_some() || !self.kept.is_empty() => {
                self.refused = self.at.is_none();
            }
            // A second visit can ask for a snapshot while the first still gets
            // every change. Replacing that copy would lose its viewport and
            // the last complete frame during synchronized output.
            Answer::Snapshot { ref pty_id, seq: Some(seq), .. }
                if self.at.as_ref().is_some_and(|(pty, at)| pty == pty_id && (seq < *at || (seq == *at && !self.partial_history))) => {}
            Answer::Snapshot { pty_id, seq: Some(seq), bytes } => {
                self.unnumbered = None;
                self.refused = false;
                out.push(Do::Load { bytes, numbered: true });
                // Even when later output overflowed the buffer, we can
                // still show every change up to the first missing number.
                let mut through = self.let_go.take().filter(|(p, _)| p == &pty_id).map_or(seq, |(_, q)| q.max(seq));
                let mut whole = true;
                let had_pushes = !self.kept.is_empty();
                let mut at = seq;
                for (p, q, change) in std::mem::take(&mut self.kept) {
                    if p != pty_id || q <= at {
                        continue;
                    }
                    through = through.max(q);
                    if !whole || q != at + 1 {
                        whole = false;
                        continue;
                    }
                    at = q;
                    out.push(Do::Apply(change));
                }
                self.kept_bytes = 0;
                // An oversized final change may have left no later
                // number in the buffer to reveal the gap.
                whole &= at == through;
                // An answer asked for before the gap can be older than the
                // screen, which must never go back.
                let newer = whole || self.screen.as_ref() != Some(&pty_id) || at > self.reached;
                if newer {
                    (self.screen, self.reached) = (Some(pty_id.clone()), at);
                } else {
                    out.clear();
                }
                if whole {
                    self.at = Some((pty_id, at));
                } else {
                    self.let_go = Some((pty_id, through));
                    self.at = None;
                    // A peer that gives us the same stale snapshot twice
                    // must not provoke an endless attach loop.
                    again |= had_pushes || newer;
                    self.refused = !again;
                }
            }
            // (From a daemon that numbers nothing: loaded, and what comes written as it comes.)
            Answer::Snapshot { pty_id, seq: None, bytes } => {
                self.at = None;
                self.screen = Some(pty_id.clone());
                self.unnumbered = Some(pty_id);
                self.refused = false;
                out.push(Do::Load { bytes, numbered: false });
                self.clear_kept();
            }
            // (The copy in step, asked again (the same agent shown again): it holds its
            // place, what was kept meanwhile is in it, and nothing is said over it. Said,
            // the words stayed over a screen in step, its pushes applied with nothing
            // asked.)
            Answer::Refused | Answer::Failed if self.at.is_some() => self.clear_kept(),
            Answer::Refused => {
                // A prompt can arrive just before the refusal and be the last
                // output the host sends until the person types.
                again |= !ended && self.pushed_while_asking;
                self.refused = true;
            }
            Answer::Failed if !ended && self.let_go.is_some() && !self.refused => {
                // Retry a broken gap repair once, then wait for fresh output.
                self.refused = true;
                again = true;
            }
            Answer::Failed => {}
        }
        if !matches!(out.first(), Some(Do::Load { .. })) {
            self.ready = None;
        } else if self.denied() {
            self.revoked = Arc::default();
        }
        if again && let Some(n) = self.ask() {
            out.push(Do::Attach(n));
        }
        out
    }

    /// A change of the shown terminal pushed (`pty_id` and `seq` none from a daemon that
    /// doesn't number them): what the window does.
    pub fn pushed(&mut self, pty_id: Option<&str>, seq: Option<u64>, change: Change) -> Vec<Do> {
        // Already queued output cannot reopen a terminal. A fresh visit
        // can ask for it and keep changes arriving during that attach.
        if self.shown.is_none() || (self.denied() && self.asked.is_none()) {
            return Vec::new();
        }
        let (Some(pty_id), Some(seq)) = (pty_id, seq) else {
            // A legacy peer omits both fields. Never mix unsequenced
            // bytes into a numbered copy or write before an attach.
            if pty_id.is_none() && seq.is_none() && self.refused() && self.let_go.is_none() && self.kept.is_empty() {
                return self.ask().map(Do::Attach).into_iter().collect();
            }
            if pty_id.is_some() || seq.is_some() || self.unnumbered.is_none() {
                return Vec::new();
            }
            return match change {
                Change::Out(_) => vec![Do::Apply(change)],
                Change::Size(..) | Change::Lines(_) => Vec::new(),
            };
        };
        if let Some((at_pty, at)) = &mut self.at
            && at_pty == pty_id
        {
            if seq <= *at {
                return Vec::new();
            }
            if seq == *at + 1 {
                *at = seq;
                return vec![Do::Apply(change)];
            }
        }
        // (No place for it: another terminal, a number missing, or none known yet. Kept for
        // the snapshot, which is asked for where none is waiting. One waiting is not asked
        // again for it: what it pushed after that snapshot is applied from the kept, and
        // asked again only where a number is missing then. Asked again for each, a
        // terminal streaming while its snapshot came asked for it without end.)
        if let Some((pty, at)) = self.at.take()
            && at != GONE
        {
            self.reached = at;
            self.let_go = Some((pty, at));
        }
        self.unnumbered = None;
        self.keep(pty_id, seq, change);
        if self.asked.is_some() {
            self.pushed_while_asking = true;
            return Vec::new();
        }
        self.ask().map(Do::Attach).into_iter().collect()
    }

    fn keep(&mut self, pty_id: &str, seq: u64, change: Change) {
        self.kept_bytes += change.cost(pty_id);
        self.kept.push_back((pty_id.to_owned(), seq, change));
        while self.kept_bytes > KEPT_MOST {
            // An early snapshot can use the first change. A late one
            // can cover the gap and use the tail. Drop an oversized
            // change even when it arrived alone.
            let keep_first = self.before_ask == 0 && self.kept.len() > 1 && self.kept.front().is_some_and(|(p, ..)| p == pty_id);
            let (p, q, gone) = self.kept.remove(usize::from(keep_first)).unwrap();
            self.before_ask = self.before_ask.saturating_sub(1);
            self.kept_bytes -= gone.cost(&p);
            if self.let_go.as_ref().is_none_or(|(old, at)| *old != p || *at < q) {
                self.let_go = Some((p, q));
            }
        }
    }

    fn clear_kept(&mut self) {
        self.kept.clear();
        self.kept_bytes = 0;
        self.before_ask = 0;
        self.let_go = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(seq: u64) -> Answer {
        Answer::Snapshot { pty_id: "p1".into(), seq: Some(seq), bytes: b"x".to_vec() }
    }

    fn out(bytes: &[u8]) -> Change {
        Change::Out(bytes.to_vec())
    }

    #[test]
    fn a_quiet_terminal_recovers_after_an_early_push_and_a_snapshot_refusal() {
        let mut s = TermSync::default();
        s.show(Some(("t".into(), "a".into())));
        let first = s.ask().unwrap();
        assert!(s.pushed(Some("p1"), Some(5), out(b"$")).is_empty());
        let [Do::Attach(retry)] = s.answered(first, Answer::Refused, false)[..] else { panic!("the prompt arrived but the pane stayed blank") };
        assert_eq!(s.answered(retry, snapshot(4), false), [Do::Load { bytes: b"x".to_vec(), numbered: true }, Do::Apply(out(b"$"))]);
        assert_eq!(s.input_pty(), Some("p1"));
    }

    #[test]
    fn a_failed_gap_recovery_retries_once_and_restores_input_only_on_a_whole_copy() {
        let mut s = TermSync::default();
        s.show(Some(("t".into(), "a".into())));
        let first = s.ask().unwrap();
        s.answered(first, snapshot(4), false);
        let [Do::Attach(n)] = s.pushed(Some("p1"), Some(6), out(b"$"))[..] else { panic!("missed change 5") };
        let [Do::Attach(retry)] = s.answered(n, Answer::Failed, false)[..] else { panic!("the failed refresh left the terminal without input") };
        assert_eq!(s.input_pty(), None);
        assert_eq!(s.answered(retry, snapshot(5), false), [Do::Load { bytes: b"x".to_vec(), numbered: true }, Do::Apply(out(b"$"))]);
        assert_eq!(s.input_pty(), Some("p1"));
        let [Do::Attach(n)] = s.pushed(Some("p1"), Some(8), out(b"!"))[..] else { panic!("missed change 7") };
        let [Do::Attach(retry)] = s.answered(n, Answer::Failed, false)[..] else { panic!("no retry for the new gap") };
        assert!(s.answered(retry, Answer::Failed, false).is_empty(), "a silent peer kept the window asking");
        assert_eq!(s.input_pty(), None);
    }

    /// The same agent shown again while its copy is in step (a press on its row, Show
    /// Agent): a change written after the host took the new snapshot, come before it,
    /// stays in the copy without a replay. A refusal also leaves the copy in
    /// step, nothing said over it. (The snapshot was loaded over change 5 and nothing asked
    /// for it, the lead's proof; refused, the pane said its screen was still to come over a
    /// screen in step, for as long as nothing asked again.)
    #[test]
    fn the_same_agent_asked_again_in_step_loses_nothing_pushed_meanwhile() {
        let mut s = TermSync::default();
        assert!(s.show(Some(("t".into(), "a".into()))));
        let n = s.ask().expect("the first ask");
        assert_eq!(s.answered(n, snapshot(4), false), [Do::Load { bytes: b"x".to_vec(), numbered: true }]);
        assert!(!s.show(Some(("t".into(), "a".into()))), "the same agent was another");
        let n = s.ask().expect("the second ask");
        assert_eq!(s.pushed(Some("p1"), Some(5), out(b"!")), [Do::Apply(out(b"!"))]);
        assert!(s.answered(n, snapshot(4), false).is_empty(), "a late snapshot displaced change 5");
        let n = s.ask().expect("the third ask");
        assert_eq!(s.pushed(Some("p1"), Some(6), out(b"?")), [Do::Apply(out(b"?"))]);
        assert!(s.answered(n, Answer::Refused, false).is_empty());
        assert!(!s.refused(), "a copy in step was said to be still to come");
        assert_eq!(s.pushed(Some("p1"), Some(7), out(b".")), [Do::Apply(out(b"."))]);
    }

    /// A run shown again while its attach is out, its end known by the answer: with nothing
    /// missing after it, the answer is its last screen, and the ask made meanwhile isn't made
    /// again, a failure's either. (Asked again, the host answered that the run has no
    /// terminal, and those words took its last screen's place.) Where a change after it is
    /// missing, or more came than is kept, it is shown and asked for once more, and the same
    /// answer again changes nothing.
    #[test]
    fn an_ended_run_is_asked_for_again_only_where_a_change_is_missing_after_its_answer() {
        let load = || Do::Load { bytes: b"x".to_vec(), numbered: true };
        let mut s = TermSync::default();
        s.show(Some(("t".into(), "a".into())));
        let n = s.ask().expect("the first ask");
        assert_eq!(s.ask(), None, "shown again while it is asked");
        assert_eq!(s.answered(n, snapshot(10), true), [load()], "an ended run's answer");

        let n = s.ask().expect("asked again");
        assert_eq!(s.ask(), None);
        assert!(s.answered(n, Answer::Failed, true).is_empty(), "an ended run was asked for again after a failure");

        let mib = vec![b'.'; 1 << 20];
        let one_missing = vec![(12, out(b"!"))];
        let more_than_kept = (11..=20).map(|seq| (seq, Change::Out(mib.clone()))).collect::<Vec<_>>();
        for (pushed, last, starts_at_snapshot) in [(one_missing, 12, false), (more_than_kept, 20, true)] {
            let mut s = TermSync::default();
            s.show(Some(("t".into(), "a".into())));
            let n = s.ask().expect("the first ask");
            for (seq, change) in pushed {
                assert!(s.pushed(Some("p1"), Some(seq), change).is_empty());
            }
            let answered = s.answered(n, snapshot(10), true);
            let [Do::Load { .. }, changes @ .., Do::Attach(retry)] = &answered[..] else { panic!("missing the refresh after change {last}") };
            assert_eq!(!changes.is_empty(), starts_at_snapshot);
            assert!(s.answered(*retry, snapshot(10), true).is_empty(), "the same answer again was loaded again, or asked for without end");
            assert_eq!(s.attached_pty(), None);
            let n = s.ask().expect("shown again");
            assert_eq!(s.answered(n, snapshot(last), true), [load()], "the whole last screen");
        }
    }

    /// Even a large burst needs no replay when it was delivered in full.
    /// A gap during a repeat attach still needs a snapshot that covers it.
    #[test]
    fn a_repeat_attach_reloads_only_when_the_copy_falls_behind() {
        let mut s = TermSync::default();
        s.show(Some(("t".into(), "a".into())));
        let n = s.ask().expect("the first ask");
        s.answered(n, snapshot(4), false);
        let n = s.ask().expect("the second ask");
        let mib = vec![b'.'; 1 << 20];
        for seq in 5..14 {
            s.pushed(Some("p1"), Some(seq), Change::Out(mib.clone()));
        }
        assert!(s.answered(n, snapshot(4), false).is_empty(), "a burst already applied triggered a reload");
        assert_eq!(s.pushed(Some("p1"), Some(14), Change::Size(80, 25)), [Do::Apply(Change::Size(80, 25))]);
        let n = s.ask().unwrap();
        assert!(s.pushed(Some("p1"), Some(16), out(b"!")).is_empty());
        let [Do::Attach(retry)] = s.answered(n, snapshot(13), false)[..] else { panic!("a gap showed an incomplete snapshot") };
        assert!(s.answered(retry, snapshot(14), false).is_empty(), "a stale peer started an attach loop");
        assert!(s.refused());
        let [Do::Attach(retry)] = s.pushed(Some("p1"), Some(17), out(b"?"))[..] else { panic!("no fresh base after a gap") };
        assert_eq!(s.answered(retry, snapshot(16), false), [Do::Load { bytes: b"x".to_vec(), numbered: true }, Do::Apply(out(b"?"))]);
    }

    /// A program that writes 3 MiB a second, all of it brought here, while each snapshot takes
    /// 4 seconds to come: more is pushed meanwhile than is kept. Each snapshot is shown as it
    /// comes, newer than the last, with one ask waiting at a time; and once the program
    /// pauses, the next is whole. (Each was thrown away for the changes missing after it, and
    /// the pane stayed blank for as long as the program wrote.)
    #[test]
    fn a_program_that_outruns_its_snapshots_is_shown_as_each_one_comes() {
        const WRITE: usize = 64 << 10;
        const MEANWHILE: usize = 4 * (3 << 20) / WRITE;
        const { assert!(MEANWHILE * WRITE > KEPT_MOST) };
        let mut s = TermSync::default();
        s.show(Some(("t".into(), "a".into())));
        let first = s.ask().unwrap();
        s.answered(first, snapshot(1), false);
        // The gap that prompts the refresh is already in the new snapshot.
        let [Do::Attach(mut ask)] = s.pushed(Some("p1"), Some(3), out(b"gap"))[..] else { panic!("no refresh") };
        let mut written = 3u64;
        let screen = |seq: u64| Answer::Snapshot { pty_id: "p1".into(), seq: Some(seq), bytes: seq.to_string().into_bytes() };
        for _ in 0..5 {
            let holds = written;
            for _ in 0..MEANWHILE {
                written += 1;
                let mut bytes = vec![b'.'; WRITE];
                bytes[..8].copy_from_slice(&written.to_le_bytes());
                assert!(s.pushed(Some("p1"), Some(written), Change::Out(bytes)).is_empty(), "written with no screen, or asked for again while one is asked");
            }
            let done = s.answered(ask, screen(holds), false);
            let [Do::Load { bytes, numbered: true }, changes @ .., Do::Attach(next)] = &done[..] else { panic!("the screen up to change {holds} came and wasn't shown: {} steps", done.len()) };
            assert_eq!(*bytes, holds.to_string().into_bytes());
            assert!(!changes.is_empty(), "the first change after the snapshot was lost");
            for (i, change) in changes.iter().enumerate() {
                let Do::Apply(Change::Out(bytes)) = change else { panic!("expected output") };
                assert_eq!(&bytes[..8], &(holds + i as u64 + 1).to_le_bytes(), "output crossed a gap");
            }
            assert_eq!(s.attached_pty(), None, "typed into with changes missing");
            ask = *next;
        }
        assert_eq!(s.answered(ask, screen(written), false), [Do::Load { bytes: written.to_string().into_bytes(), numbered: true }]);
        assert_eq!(s.pushed(Some("p1"), Some(written + 1), out(b"$")), [Do::Apply(out(b"$"))]);
    }
}

#[cfg(test)]
mod window_tests;
