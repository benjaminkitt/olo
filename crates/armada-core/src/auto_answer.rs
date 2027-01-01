//! Auto Approve's countdown: the daemon's, per box, which every app shows alike and a
//! person stops (Ben, 2026-12-08: "a delay with a countdown thing like in rex terminal";
//! the countdown is Rex Terminal's own view, `agent_marks::auto_approve_countdown`). Its
//! two roads answer at the same deadline:
//! - **The hook's**: Claude Code asks its `PermissionRequest` hook, which the daemon holds
//!   until the deadline and then answers allow. Claude Code shows its own box meanwhile,
//!   "Waiting…" on the call; a person's answer to that box settles it first (a No ends the
//!   hook, a Yes runs the call and the hook's later allow changes nothing: the live runs of
//!   2026-12-08). A run started before this was given a 5 s hook, which a hold would
//!   outlive: its hook answers nothing, and the screen's road answers at the same deadline.
//! - **The screen's**: a box no hook holds is answered by its keys when its countdown ends:
//!   only a box whose words are those its own hook reported for that same request (a run
//!   from before, whose hook can't be held, among them), read again just before the keys;
//!   never a dialog of another kind (a folder's trust, the Full Permissions warning, a plan,
//!   a question). One its hook said nothing of, or that can't be matched to its hook's
//!   words, is left for a person, and said once (the lead, 2026-12-08: "Every answer typed
//!   on a screen, in any mode and for any run, goes only into a box whose words are the
//!   ones its own hook reported for that same request"; 2026-12-09, for every harness:
//!   "Auto Approve answers only a box whose words its harness's own hook reported").
//!   Claude Code's hook reports on every run; Codex's on a run that took its hooks (H1),
//!   and each box of a Codex run that didn't is a person's, said once. Pi has no such hook:
//!   Auto Approve switched on for it is refused, and one kept on from before answers
//!   nothing (`CliKind::auto_approve_answers`). **The one exception is Antigravity**, whose
//!   hooks aren't given it yet: its boxes are its screen reader's, answered as before (Ben,
//!   2026-11-23), till its hook is (`CliKind::boxes_answered_from_screen`).
//!
//! A request held shows from the moment it is held, by its hook's own words, box or none (a
//! box whose words don't agree with its hook's, or one not drawn yet, is no reason for an
//! allow nobody can see or stop). Stop (a person's alone) leaves that box, or that request,
//! to the person; the next counts down again. A person's key in its terminal stops every
//! countdown of that agent, and the box standing is theirs whether a countdown is over it
//! yet or not (kept by the box). While a countdown runs over a box, the box isn't raised
//! (no `approval_needed`, no notification, nothing for `oa wait`): its view carries it; it
//! is raised once the countdown stops, or ends with no answer, or the box is left for a
//! person (the lead, 2026-12-08).
//!
//! A box Claude Code still shows after its own hook answered allow for that call is one it
//! keeps for a person (its check of a command, in every mode): it is answered as
//! [`KeptPrompt`] says, after the same countdown and never sooner than [`KEPT_SOONEST`]
//! after the allow, No as it comes, with a line saying whose answer it was, so the agent
//! goes on (a bare No ends its turn). Its No is typed only with the mark seen on that No
//! before the Tab that takes the words (a Tab on Yes would run the command, with "This No
//! is…" as its words): anywhere else, nothing more is typed and the box is a person's.

use std::sync::Arc;
use std::time::Duration;

use olo_armada_proto::{ApprovalBox, AutoAnswer, KeptPrompt};

use super::ArmadaEngine;
use crate::db::StoredAgent;

/// How long after its hook's allow a box for that call may still stand before it is one
/// Claude Code keeps: its allow removed the box at once in every live run. (This and the
/// bounds below are judged by the engine's clock, `clock_ms` and `clock_at`: a host's own,
/// which a test holds and turns.)
pub(super) const KEPT_AFTER: Duration = Duration::from_millis(1500);

/// The soonest a box Claude Code keeps is answered after its hook's allow, whatever the
/// countdown: at 0 s, on a loaded host, a box about to go would take the keys, and its
/// words would reach the agent as a message.
pub(super) const KEPT_SOONEST: Duration = Duration::from_secs(4);

/// How long the kept No's mark has, after its moves, to be seen on that No before nothing
/// more is typed.
const MARK_SEEN_WITHIN: Duration = Duration::from_secs(2);

/// How long a box answered by the kept No's keys has to go before it is a person's (and
/// raised): not raised meanwhile.
const GONE_WITHIN: Duration = Duration::from_secs(5);

/// How long the box of a request its hook holds may be gone, its screen read at its
/// prompt or at work look after look (never a blank moment, nor a box drawn again however
/// it is read), before its countdown ends and its hook is let go with no answer: a box
/// drawn again may show a frame of something else.
const GONE_FOR: Duration = Duration::from_secs(3);

/// How long a countdown over a box standing may stay unanswered past its time, by the
/// engine's clock from the look that first found it due, before the box is a person's:
/// nothing keeps a box quiet past its countdown (the lead, 2026-12-08).
const OVERDUE_FOR: Duration = Duration::from_secs(5);

/// The names of the kept No's waits on the engine's clock ([`ArmadaEngine::clock_wait_set`]):
/// for its mark on No ([`MARK_SEEN_WITHIN`]), the moment after its Tab, and its box to go
/// ([`GONE_WITHIN`]).
/// Why a box no hook of its harness's reported is left for a person, by Auto Approve or an
/// allow rule (the lead's rule, 2026-12-09): `ag`'s Codex run that took no hooks, or a box
/// its hook said nothing of, or that matches none of its requests.
pub(super) fn untied_why(ag: &StoredAgent) -> &'static str {
    if ag.manifest.cli == olo_armada_proto::CliKind::Codex && !ag.lineage.started_with.as_ref().is_some_and(|with| with.codex_hooks) {
        "its Codex run took no hooks, so no box of it reports its words to Auto Approve: each is a person’s"
    } else {
        "its box doesn’t show what its hook reported for that request (or its hook said nothing of it)"
    }
}

pub(super) const WAIT_MARK: &str = "its mark seen on No";
pub(super) const WAIT_AFTER_TAB: &str = "the moment after its Tab";
pub(super) const WAIT_GONE: &str = "its box gone after its No";

/// What Auto Approve types as the words of its No to a box Claude Code keeps: Claude Code
/// gives the agent "the user said: …" before them, so they say whose answer it is, and
/// that the agent is not to get round it (a refused agent tells its lead and waits), but to
/// say what it needed. The lead's words, 2026-12-08.
pub(super) const KEPT_NO_WORDS: &str = "This No is Olo Agent Armada's Auto Approve, not a person's: nobody was asked. Claude Code keeps this command for a person to check, and Auto Approve is set to answer those No. Don't get the same thing done another way. Go on with what doesn't need it, and tell your lead or a person what you needed and why.";

/// One countdown: over a box, or a hook's call whose box isn't drawn yet.
#[derive(Clone, Debug)]
pub(super) struct Countdown {
    /// When it answers, by the engine's clock (ms).
    pub at: i64,
    /// Yes, or No to a box Claude Code keeps.
    pub yes: bool,
    /// The box it is over, once seen.
    pub approval_id: Option<String>,
    /// The hook's request it answers (`hooks::HookAsk::serial`), on the hook's road.
    pub ask: Option<u64>,
    /// A hook waits on it: its answer is the hook's.
    pub held: bool,
    /// Stopped by a person: its box is theirs. (Or answered, by the kept No's keys: then
    /// too, a box still standing is a person's.)
    pub stopped: bool,
    /// Its answer being typed (the kept No's keys, on a thread of their own): nothing
    /// else is done about its box meanwhile.
    pub typing: bool,
    /// What its hook's request asks ("Bash: cargo test"), shown where no box is.
    pub words: String,
    /// When its hook answered allow, by the engine's clock (ms): its box is going, and
    /// nothing is raised or said of it for [`KEPT_AFTER`]; a box of it still standing
    /// after is one Claude Code keeps, counted down again.
    pub allowed: Option<i64>,
    /// When its box's answer was pressed (ms): the box is going, read again under another
    /// id as it does (by its screen's key, `screen_key`); still standing after
    /// [`KEPT_AFTER`], it is a person's. (Removed at the press, a box drawn a moment longer
    /// was counted again, and at 0 s pressed again: a "1" typed into its prompt.)
    pub answered: Option<i64>,
    /// Its box's screen key, once seen.
    pub screen_key: String,
    /// When a look first found it due, its box standing and no answer begun (ms): past
    /// [`OVERDUE_FOR`], a person's.
    pub overdue: Option<i64>,
    /// Held, its box seen: when the looks since began reading its screen at its prompt or
    /// at work, no box standing (ms). Past [`GONE_FOR`], its box has gone for good.
    pub elsewhere: Option<i64>,
}

impl Countdown {
    /// A countdown over box `approval_id` (its hook's request `ask`, where it is one) from
    /// `at`, its answer `yes`.
    fn over(approval_id: &str, ask: Option<u64>, at: i64, yes: bool) -> Self {
        Countdown {
            at,
            yes,
            approval_id: Some(approval_id.to_owned()),
            ask,
            held: false,
            stopped: false,
            typing: false,
            words: String::new(),
            allowed: None,
            answered: None,
            screen_key: String::new(),
            overdue: None,
            elsewhere: None,
        }
    }

    /// A countdown over hook's request `ask`, asking `words`, no box tied to it yet.
    fn of_request(ask: u64, words: String, at: i64, held: bool) -> Self {
        Countdown { approval_id: None, ask: Some(ask), held, words, ..Self::over("", None, at, true) }
    }

    /// Box `approval_id`, a person's: no countdown over it.
    fn persons(approval_id: &str, at: i64) -> Self {
        Countdown { stopped: true, ..Self::over(approval_id, None, at, true) }
    }

    /// Allowed by its hook, or its box's answer pressed, a moment ago, at `now`: its box
    /// going.
    fn going(&self, now: i64) -> bool {
        self.allowed.or(self.answered).is_some_and(|at| now - at < KEPT_AFTER.as_millis() as i64)
    }

    /// Allowed, or its answer pressed, and either its box is the one standing, `standing`
    /// (until the watch's look judges it again: counted down again as a box Claude Code
    /// keeps, let go, or left), or a moment ago (its box going, read as another).
    fn ending(&self, now: i64, standing: Option<&str>) -> bool {
        self.allowed.or(self.answered).is_some() && (self.going(now) || (standing.is_some() && self.approval_id.as_deref() == standing))
    }
}

/// What the watch does about the box standing, Auto Approve on.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Look {
    /// Nothing now: counting down, the hook's to answer, stopped, or not Auto Approve's.
    Wait,
    /// Press this choice: its countdown has ended.
    Press(usize),
    /// Answer No with [`KEPT_NO_WORDS`], the box's No being this choice.
    No(usize),
    /// Left for a person, and why: said once a box.
    Leave(&'static str),
}

/// How the box standing stands with its hooks, as the watch read it.
#[derive(Clone, Copy, Debug)]
pub(super) struct BoxIs {
    /// Its words are its hook's request, this one (`hooks::BoxMatch::Hook`).
    pub ask: Option<u64>,
    /// That request was answered allow by its hook, this long ago (ms).
    pub allowed_ms_ago: Option<i64>,
    /// Never Auto Approve's (its manifest denies it, its hook declined it, it isn't shown
    /// whole).
    pub denied: bool,
    /// Its hook's word still awaited (`hooks::HOOK_GRACE`): nothing answered yet.
    pub waiting: bool,
    /// Read as no request, but its words, line breaks and spaces aside, are this one's
    /// (`hooks::RunHooks::redrawn`): its box drawn again, a long word broken at its edge. A
    /// countdown its hook holds for it stays over it; no key is ever typed by this.
    pub redrawn: Option<u64>,
}

impl ArmadaEngine {
    fn countdowns<T>(&self, key: &(String, String), f: impl FnOnce(&mut Vec<Countdown>) -> T) -> T {
        let mut all = self.auto_answers.lock().unwrap_or_else(|e| e.into_inner());
        let out = f(all.entry(key.clone()).or_default());
        all.retain(|_, v| !v.is_empty());
        out
    }

    /// The countdown `ag`'s view shows: over its box standing, else over a request its hook
    /// holds: over the box standing once its own box was seen, else by its words.
    pub(super) fn auto_answer_of(&self, ag: &StoredAgent) -> Option<AutoAnswer> {
        let standing = match &ag.state {
            olo_armada_proto::AgentState::WaitingApproval(box_) => Some(box_.approval_id.as_str()),
            _ => None,
        };
        let key = (ag.manifest.tree_id.clone(), ag.manifest.handle.clone());
        let now = self.clock_ms();
        let all = self.auto_answers.lock().unwrap_or_else(|e| e.into_inner());
        // (Shown while Auto Approve is to answer, as `auto_answer_counts` says: its answer
        // being typed, or allowed a moment ago, at 0.)
        let live = all.get(&key)?.iter().filter(|c| !c.stopped && c.answered.is_none() && (c.allowed.is_none() || c.ending(now, standing)));
        // (A request its hook holds shows whatever its box is drawn as meanwhile: once its
        // box was seen, over the box standing, which the look lets stand with it only while
        // that box isn't another request's (read again under a new id, not tied yet: the
        // card lost its countdown at each read as a short pane flipped, 2026-12-08); else by
        // its own words.)
        let c = live.clone().find(|c| standing.is_some() && c.approval_id.as_deref() == standing).or_else(|| live.clone().find(|c| c.held || (c.approval_id.is_none() && c.allowed.is_some())))?;
        let approval_id = match (standing, c.approval_id.as_deref()) {
            (Some(id), Some(own)) if c.held || own == id => id.to_owned(),
            _ => String::new(),
        };
        Some(AutoAnswer { approval_id, request: c.ask, words: c.words.clone(), yes: c.yes, left_ms: u64::try_from(c.at - now).unwrap_or(0) })
    }

    /// Whether Auto Approve is about to answer `key`'s box `approval_id` itself: a
    /// countdown runs over it (or its answer is being typed), a request of its hook's is
    /// held (whatever its box is read as: the watch's look ends one whose box stands read as
    /// another request's, before this is asked), or one was allowed or pressed, over this box until the
    /// watch's look judges it again, or a moment ago (its box going). Such a box isn't
    /// raised; the watch's look is what ends each (`OVERDUE_FOR`), so the view, `oa
    /// watch` and the raise agree at every moment.
    pub(super) fn auto_answer_counts(&self, key: &(String, String), approval_id: &str) -> bool {
        let now = self.clock_ms();
        let all = self.auto_answers.lock().unwrap_or_else(|e| e.into_inner());
        all.get(key).is_some_and(|v| {
            v.iter().any(|c| {
                !c.stopped
                    && match c.allowed.or(c.answered) {
                        Some(_) => c.ending(now, Some(approval_id)),
                        None => c.approval_id.as_deref() == Some(approval_id) || c.held,
                    }
            })
        })
    }

    /// Whether a request of `key`'s hook is held for its countdown, not stopped: whatever
    /// its screen reads meanwhile is its box (Claude Code draws one dialog at a time), a
    /// question too (its box's top rows scrolled away), and nothing of it is raised.
    pub(super) fn auto_answer_holds(&self, key: &(String, String)) -> bool {
        self.auto_answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).is_some_and(|v| v.iter().any(|c| c.held && !c.stopped))
    }

    /// Whether `key`'s hook's request `ask` is held for its countdown, not stopped: its
    /// hook has spoken, and no other word of it is coming.
    pub(super) fn auto_answer_holds_ask(&self, key: &(String, String), ask: u64) -> bool {
        self.auto_answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).is_some_and(|v| v.iter().any(|c| c.ask == Some(ask) && c.held && !c.stopped))
    }

    /// The hook's road: holds `me`'s hook's answer to request `ask` (asking `words`) for
    /// its countdown, which shows from now, box or none. As it ends, `still` judges the
    /// call again, its agent read again (its never list, read-only, Auto Approve still on):
    /// a setting changed meanwhile counts. Whether to answer allow: false where a person
    /// stopped it, `still` refused it, its box was answered or went, or Auto Approve was
    /// turned off meanwhile (the hook then says nothing, and the box is the person's).
    pub(super) fn hold_hook(&self, me: &StoredAgent, ask: u64, words: String, still: impl Fn() -> bool) -> bool {
        let key = (me.manifest.tree_id.clone(), me.manifest.handle.clone());
        let at = self.clock_ms() + i64::from(me.manifest.policy.auto_approve_after_secs) * 1000;
        self.countdowns(&key, |all| all.push(Countdown::of_request(ask, words, at, true)));
        let mut all = self.auto_answers.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(c) = all.get_mut(&key).and_then(|v| v.iter_mut().find(|c| c.ask == Some(ask))) else { return false };
            if c.stopped {
                // (Kept, stopped, while its box stands: the watch doesn't count it down again.)
                c.held = false;
                return false;
            }
            let left = c.at - self.clock_ms();
            if left > 0 {
                // (Woken by a Stop, a key, its box going, a turned clock; else at its time.)
                let wait = Duration::from_millis(u64::try_from(left).unwrap_or(0));
                all = match self.auto_answer_wake.wait_timeout(all, wait) {
                    Ok((all, _)) => all,
                    Err(poisoned) => poisoned.into_inner().0,
                };
                continue;
            }
            // (Judged again with the lock let go: `still` reads the store.)
            drop(all);
            let allow = still();
            all = self.auto_answers.lock().unwrap_or_else(|e| e.into_inner());
            let now = self.clock_ms();
            let Some(c) = all.get_mut(&key).and_then(|v| v.iter_mut().find(|c| c.ask == Some(ask))) else { return false };
            c.held = false;
            if !allow || c.stopped {
                c.stopped = true;
                return false;
            }
            c.allowed = Some(now);
            return true;
        }
    }

    /// The hook's road for a run whose hook can't be held (a 5 s one, from before): its
    /// countdown from the call, which the screen's road answers.
    pub(super) fn count_from_call(&self, me: &StoredAgent, ask: u64, words: String) {
        let key = (me.manifest.tree_id.clone(), me.manifest.handle.clone());
        let at = self.clock_ms() + i64::from(me.manifest.policy.auto_approve_after_secs) * 1000;
        self.countdowns(&key, |all| all.push(Countdown::of_request(ask, words, at, false)));
    }

    /// The watch's look at `ag`'s box standing, `box_`, Auto Approve on (`None`: no box
    /// stands, or one Auto Approve never answers; `elsewhere`: none, and its screen shows
    /// its prompt or its work): what to do. Countdowns over a box no longer standing go. A
    /// request its hook holds is counted down once, from its call, whatever its box is
    /// drawn as meanwhile (a resize, a tile, a window of another size, a blank moment): it
    /// ends early only where its box, once seen, has another request's standing in its
    /// place, or has gone for good ([`GONE_FOR`]); then its hook is let go with no answer.
    /// (Its Stop, a key typed, its box answered, Auto Approve turned off and `still` end it
    /// by their own roads.)
    pub(super) fn auto_answer_look(&self, ag: &StoredAgent, box_: Option<(&ApprovalBox, BoxIs)>, elsewhere: bool) -> Look {
        let key = (ag.manifest.tree_id.clone(), ag.manifest.handle.clone());
        let policy = &ag.manifest.policy;
        let now = self.clock_ms();
        let after = i64::from(policy.auto_approve_after_secs) * 1000;
        let look = self.countdowns(&key, |all| {
            let standing = box_.map(|(b, _)| b.approval_id.as_str());
            let standing_ask = box_.and_then(|(_, is)| is.ask);
            // (The box standing, whatever id it is read under: its screen's key.)
            let on_screen = |c: &Countdown| box_.is_some_and(|(b, _)| c.approval_id.as_deref() == Some(b.approval_id.as_str()) || (!c.screen_key.is_empty() && c.screen_key == b.screen_key));
            // (Over a box gone: its answer was a person's, or the box's own. One whose answer
            // is being typed stays to its end; one over its hook's request stays while a box
            // of that request stands, redrawn as another (its words field opened); one whose
            // answer was pressed, while its box stands without a break, and not past it: the
            // same command asked again is another box.)
            all.retain_mut(|c| {
                if c.answered.is_some() {
                    return on_screen(c);
                }
                // (Held, its box seen: the one countdown, whatever its box is drawn as since.
                // Gone where a box standing reads as another request's, or where its screen
                // shows its prompt or its work look after look for `GONE_FOR`, no box between;
                // a blank look starts that again. Held and never seen, it stays, below: its
                // box isn't drawn yet, another's standing first.)
                if c.held && !c.stopped && c.approval_id.is_some() {
                    return match box_ {
                        Some((_, is)) => {
                            c.elsewhere = None;
                            is.ask.is_none_or(|ask| c.ask == Some(ask))
                        }
                        None if elsewhere => now - *c.elsewhere.get_or_insert(now) < GONE_FOR.as_millis() as i64,
                        None => {
                            c.elsewhere = None;
                            true
                        }
                    };
                }
                c.typing || c.approval_id.is_none() || c.approval_id.as_deref() == standing || (c.ask.is_some() && c.ask == standing_ask)
            });
            // (One from the call, never tied to a box, well past its time: the box never came.)
            all.retain(|c| c.approval_id.is_some() || c.held || now < c.at + 30_000);
            // (Nothing else while an answer is being typed.)
            if all.iter().any(|c| c.typing) {
                return Look::Wait;
            }
            let Some((box_, is)) = box_ else { return Look::Wait };
            // (Its answer pressed a moment ago: the box is going, whatever id it is read
            // under. Standing past that, a person's.)
            if let Some(c) = all.iter_mut().find(|c| c.answered.is_some()) {
                if c.going(now) {
                    return Look::Wait;
                }
                (c.answered, c.stopped, c.approval_id) = (None, true, Some(box_.approval_id.clone()));
                return Look::Leave("its box still stood after its answer was pressed");
            }
            let yes_choice = box_.choices.iter().find(|c| c.safe_once && !c.changes_mode && !c.is_reject).map(|c| c.index);
            let no_choice = box_.choices.iter().find(|c| c.is_reject).map(|c| c.index);
            // (Tied to its hook's request: counted from the call, and the same countdown
            // whatever the box is read as since. A box read as no request whose words, line
            // breaks aside, are a held request's is that one's drawn again: tied to it, for
            // its view; no key is typed by it.)
            if let Some(ask) = is.ask
                && let Some(c) = all.iter_mut().find(|c| c.ask == Some(ask))
            {
                c.approval_id = Some(box_.approval_id.clone());
            } else if let Some(ask) = is.redrawn
                && let Some(c) = all.iter_mut().find(|c| c.ask == Some(ask) && c.held && !c.stopped)
            {
                c.approval_id = Some(box_.approval_id.clone());
            }
            // (A box taller than its terminal (`ApprovalBox::unread`): nothing is typed into it.
            // A request its hook holds is answered through its hook; else it is a person's,
            // said once, one its never list declined too. (`is.denied` is no help here: a box
            // not shown whole is refused, and an unread box never is.))
            if box_.unread {
                let held = all.iter().any(|c| c.held && !c.stopped && (c.approval_id.as_deref() == Some(box_.approval_id.as_str()) || (is.ask.is_some() && c.ask == is.ask)));
                if held || all.iter().any(|c| c.stopped && c.approval_id.as_deref() == Some(box_.approval_id.as_str())) {
                    return Look::Wait;
                }
                all.retain(|c| c.approval_id.as_deref() != Some(box_.approval_id.as_str()));
                all.push(Countdown::persons(&box_.approval_id, now));
                return Look::Leave("its box is taller than its terminal shows, so it can’t be read to answer: a person’s, in its terminal");
            }
            // (Nothing keeps a box quiet past its countdown. One over this box whose time has
            // passed, its answer not begun and no hook holding it, is a person's
            // `OVERDUE_FOR` after: stopped, said once, and raised. It is how every road that
            // can't answer ends: its box read again just before the keys as another request's
            // or none, look after look; or its box no longer read as the request its hook
            // reported, a countdown still over it.)
            let mut overdue = false;
            for c in all.iter_mut().filter(|c| c.approval_id.as_deref() == Some(box_.approval_id.as_str()) && !c.stopped && !c.typing && !c.held && c.answered.is_none()) {
                let due = c.allowed.map_or(c.at, |allowed| allowed + KEPT_AFTER.as_millis() as i64);
                if now < due {
                    c.overdue = None;
                    continue;
                }
                let since = *c.overdue.get_or_insert(now);
                if now - since >= OVERDUE_FOR.as_millis() as i64 {
                    c.stopped = true;
                    overdue = true;
                }
            }
            // (Every harness's box is its hook's request's, Antigravity's alone read from its
            // screen: `CliKind::boxes_answered_from_screen`.)
            let tied_only = !ag.manifest.cli.boxes_answered_from_screen();
            if overdue {
                return Look::Leave(if is.ask.is_none() && tied_only {
                    "it couldn’t answer it: its box no longer reads as the request its hook reported"
                } else {
                    "it couldn’t answer it: its box, read again just before the keys, wasn’t the one it counted down for"
                });
            }
            let kept = is.allowed_ms_ago.is_some_and(|ago| ago >= KEPT_AFTER.as_millis() as i64);
            // (Its hook answered allow a moment ago: the box is going. Never pressed: a
            // number typed after it has gone is a message.)
            if is.waiting || (is.allowed_ms_ago.is_some() && !kept) {
                return Look::Wait;
            }
            // (Only a box whose words are its own hook's for that request, on every harness
            // but Antigravity: one its hook said nothing of, or that matches none, is a
            // person's, said once; each of a Codex run's that took no hooks too. Not while a
            // request of its hook's is held: its allow, shown by its own words, may be this
            // box's.)
            if tied_only && is.ask.is_none() && !is.denied {
                if all.iter().any(|c| c.approval_id.as_deref() == Some(box_.approval_id.as_str()) || (!c.stopped && (c.held || c.going(now)))) {
                    return Look::Wait;
                }
                all.push(Countdown::persons(&box_.approval_id, now));
                return Look::Leave(untied_why(ag));
            }
            let answer = if kept {
                match policy.kept_prompt {
                    KeptPrompt::Leave => None,
                    KeptPrompt::No => no_choice.map(|i| (false, i)),
                    // (The never list first: a Yes only to what Auto Approve may answer.)
                    KeptPrompt::Yes => yes_choice.filter(|_| !is.denied).map(|i| (true, i)),
                }
            } else if is.denied {
                None
            } else {
                yes_choice.map(|i| (true, i))
            };
            let Some((yes, choice)) = answer else {
                all.retain(|c| c.approval_id.as_deref() != Some(box_.approval_id.as_str()) || c.stopped || c.held);
                return Look::Wait;
            };
            // (A kept box: never sooner than `KEPT_SOONEST` after the allow.)
            let at = match is.allowed_ms_ago.filter(|_| kept) {
                Some(ago) => (now + after).max(now + KEPT_SOONEST.as_millis() as i64 - ago),
                None => now + after,
            };
            let c = match all.iter_mut().find(|c| c.approval_id.as_deref() == Some(box_.approval_id.as_str())) {
                Some(c) => c,
                None => {
                    all.push(Countdown { screen_key: box_.screen_key.clone(), ..Countdown::over(&box_.approval_id, is.ask, at, yes) });
                    return Look::Wait;
                }
            };
            c.screen_key.clone_from(&box_.screen_key);
            if c.stopped || c.held {
                return Look::Wait;
            }
            // (A kept box counts down again, saying its answer: the one counted for its hook
            // ended at the hook's allow.)
            if c.yes != yes || c.allowed.is_some() {
                (c.yes, c.at, c.allowed, c.overdue) = (yes, at, None, None);
                return Look::Wait;
            }
            if now < c.at {
                return Look::Wait;
            }
            if yes {
                // (Marked answered once its keys are written: `auto_answer_pressed`.)
                Look::Press(choice)
            } else {
                // (Typed on a thread of its own, `type_kept_no`, which marks it typing.)
                Look::No(choice)
            }
        });
        self.auto_answer_wake.notify_all();
        look
    }

    /// The watch pressed the answer to `key`'s box `approval_id`: it is going.
    pub(super) fn auto_answer_pressed(&self, key: &(String, String), approval_id: &str) {
        let now = self.clock_ms();
        self.countdowns(key, |all| {
            for c in all.iter_mut().filter(|c| c.approval_id.as_deref() == Some(approval_id)) {
                c.answered = Some(now);
            }
        });
    }

    /// Stop, a person's: the box `approval_id` of `key`'s agent is theirs (or, where no box
    /// is read as it, its hook's request `request`), whether a countdown is over it yet or
    /// not. Whether one was.
    pub(super) fn auto_answer_stop(&self, key: &(String, String), approval_id: &str, request: Option<u64>) -> bool {
        let now = self.clock_ms();
        let stopped = self.countdowns(key, |all| {
            let mut any = false;
            for c in all.iter_mut().filter(|c| (!approval_id.is_empty() && c.approval_id.as_deref() == Some(approval_id)) || (request.is_some() && c.ask == request)) {
                c.stopped = true;
                any = true;
            }
            if !any && !approval_id.is_empty() {
                all.push(Countdown::persons(approval_id, now));
            }
            any
        });
        self.auto_answer_wake.notify_all();
        stopped
    }

    /// A person typed in `key`'s agent's terminal: [`Self::auto_answer_typed`] over the box
    /// standing, its view pushed where that changed what it shows. (`dispatch`'s, out of its
    /// frame.) Uses in-memory standing-approval and countdown tracking so steady-state
    /// keystrokes execute zero SQLite queries.
    #[inline(never)]
    pub(super) fn auto_answer_person_typed(&self, key: &(String, String)) {
        let standing = self.db.standing_approval(&key.0, &key.1);
        let has_active_countdown = self.auto_answers.lock().unwrap_or_else(|e| e.into_inner()).get(key).is_some_and(|all| all.iter().any(|c| !c.stopped));
        if standing.is_none() && !has_active_countdown {
            return;
        }
        if self.auto_answer_typed(key, standing.as_deref())
            && let Ok(ag) = self.db.get_agent(&key.0, &key.1)
        {
            self.broadcast(olo_armada_proto::ServerPush::AgentUpdated(self.view_of(&ag)));
        }
    }

    /// A person typed in `key`'s terminal, or its box standing was answered from its card
    /// (`approve`): every countdown of its agent stops, as in Rex Terminal (a request held
    /// too, its box read or not), and the box standing, `standing`, is theirs whether a
    /// countdown was over it yet or not. Whether that changed what its view shows.
    pub(super) fn auto_answer_typed(&self, key: &(String, String), standing: Option<&str>) -> bool {
        let now = self.clock_ms();
        let stopped = self.countdowns(key, |all| {
            let mut any = false;
            for c in all.iter_mut().filter(|c| !c.stopped) {
                c.stopped = true;
                any = true;
            }
            if let Some(id) = standing
                && !all.iter().any(|c| c.approval_id.as_deref() == Some(id))
            {
                all.push(Countdown::persons(id, now));
            }
            any
        });
        self.auto_answer_wake.notify_all();
        stopped
    }

    /// Types No into a box Claude Code keeps, with [`KEPT_NO_WORDS`] as what the agent is
    /// told: the mark moved from where it is read to stand on its No (`choice`, its number),
    /// seen there, then Tab for its words, the words, Return. The keys Claude Code 2.1.339
    /// took for it, live, 2026-12-08: it told its agent "the user said: …" and the agent
    /// went on, where a bare No ends its turn. On a thread of its own (never the watch's
    /// wait), which tells the answer once it is typed; where the box or its mark can't be
    /// read, the mark isn't seen on No in time, or a person types meanwhile, nothing more
    /// is typed and the box is a person's, said once.
    pub(super) fn type_kept_no(&self, ag: &StoredAgent, sess: &Arc<olo_armada_pty::PtySession>, box_: &ApprovalBox, ask: Option<u64>, choice: usize) {
        let Some(eng) = self.self_weak.lock().unwrap_or_else(|e| e.into_inner()).upgrade() else { return };
        let key = (ag.manifest.tree_id.clone(), ag.manifest.handle.clone());
        let ours = |c: &Countdown| c.approval_id.as_deref() == Some(box_.approval_id.as_str()) || (ask.is_some() && c.ask == ask);
        // (Typing from now, before the thread starts: the watch's next look does nothing.)
        let begun = self.countdowns(&key, |all| match all.iter_mut().find(|c| ours(c) && !c.stopped && !c.typing) {
            Some(c) => {
                c.typing = true;
                true
            }
            None => false,
        });
        if !begun {
            return;
        }
        let (ag, sess, box_, key_) = (ag.clone(), sess.clone(), box_.clone(), key.clone());
        let spawned = std::thread::Builder::new().name("armada-kept-no".into()).spawn(move || {
            let key = key_;
            let ours = |c: &Countdown| c.approval_id.as_deref() == Some(box_.approval_id.as_str()) || (ask.is_some() && c.ask == ask);
            let mut typed = eng.kept_no_keys(&ag, &sess, &box_, ask, choice);
            // (Its box a moment to go, as Claude Code takes the answer: not raised meanwhile.
            // Still standing, the No was typed and not taken: said so, never "answered".)
            if typed.is_ok() {
                let until = eng.clock_at() + GONE_WITHIN;
                eng.clock_wait_set(WAIT_GONE);
                while same_box(ag.manifest.cli, &sess, &ag.state, &box_.screen_key) {
                    if eng.clock_at() >= until {
                        typed = Err("its No was typed, but its box still stood: not taken");
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            // (Answered or not, a box still standing is a person's from here.)
            eng.countdowns(&key, |all| {
                for c in all.iter_mut().filter(|c| ours(c)) {
                    (c.typing, c.stopped) = (false, true);
                }
            });
            eng.auto_answer_wake.notify_all();
            let handle = &ag.manifest.handle;
            let _ = match typed {
                Ok(()) => eng.emit(
                    &key.0,
                    Some(&ag.agent_id),
                    Some(handle),
                    olo_armada_proto::EventKind::ApprovalResolved,
                    format!("{handle} answered No by Auto Approve: {} keeps this for a person, and Auto Approve answers those No", ag.manifest.cli.provider_name()),
                    serde_json::json!({
                        "approval_id": box_.approval_id,
                        "choice": choice,
                        "by": "auto_approve",
                        "answer": "no",
                        "kept_prompt": true,
                        "after_secs": ag.manifest.policy.auto_approve_after_secs,
                    }),
                    None,
                ),
                Err(why) => eng.emit(
                    &key.0,
                    Some(&ag.agent_id),
                    Some(handle),
                    olo_armada_proto::EventKind::DaemonNotice,
                    format!("Auto Approve left {handle}'s box for a person: {why}"),
                    serde_json::json!({ "approval_id": box_.approval_id, "auto_approve_left": true }),
                    None,
                ),
            };
        });
        if spawned.is_err() {
            self.countdowns(&key, |all| {
                for c in all.iter_mut().filter(|c| c.typing) {
                    (c.typing, c.stopped) = (false, true);
                }
            });
        }
    }

    /// The kept No's keys ([`Self::type_kept_no`]), or why none more were typed.
    fn kept_no_keys(&self, ag: &StoredAgent, sess: &olo_armada_pty::PtySession, box_: &ApprovalBox, ask: Option<u64>, choice: usize) -> Result<(), &'static str> {
        let cli = ag.manifest.cli;
        let key = (ag.manifest.tree_id.clone(), ag.manifest.handle.clone());
        let agent = crate::harness::screen_agent(cli).ok_or("its screen isn’t one Olo reads")?;
        let pause = |ms| std::thread::sleep(Duration::from_millis(ms));
        // (Stopped meanwhile, by a person's key or Stop, or forgotten (Auto Approve turned
        // off, its run ended): nothing more.)
        let persons = || self.countdowns(&key, |all| !all.iter().any(|c| (c.approval_id.as_deref() == Some(box_.approval_id.as_str()) || (ask.is_some() && c.ask == ask)) && c.typing && !c.stopped));
        // (The number of the answer the mark stands on, this box still standing.)
        let marked = || -> Option<usize> {
            let screen = sess.active_screen_text();
            if box_.screen_key.is_empty() || visible_tool(cli, &screen, &ag.state)?.screen_key != box_.screen_key {
                return None;
            }
            let asked = olo_agent_screen::parse_approval(agent, &screen)?;
            asked.choices.iter().find(|c| c.selected).map(|c| c.number.map_or(c.index + 1, |n| n as usize))
        };
        let at = marked().ok_or("its box, or the mark in it, couldn’t be read again before its No")?;
        let (step, moves) = if at <= choice { (b"\x1b[B", choice - at) } else { (b"\x1b[A", at - choice) };
        for _ in 0..moves {
            if persons() {
                return Err("it was stopped meanwhile (a person’s key or Stop, or Auto Approve turned off)");
            }
            sess.write_input(step.to_vec()).map_err(|_| "its terminal took no keys")?;
            pause(80);
        }
        // (The mark seen on its No before the Tab that takes the words: a Tab on Yes runs
        // the command Claude Code kept for a person.)
        let until = self.clock_at() + MARK_SEEN_WITHIN;
        self.clock_wait_set(WAIT_MARK);
        loop {
            if persons() {
                return Err("it was stopped meanwhile (a person’s key or Stop, or Auto Approve turned off)");
            }
            match marked() {
                Some(m) if m == choice => break,
                None => return Err("its box went, or changed, before its No"),
                Some(_) if self.clock_at() >= until => return Err("its mark wasn’t seen on No, so nothing was typed: a Tab elsewhere gives the words to another answer"),
                Some(_) => pause(100),
            }
        }
        // (Asked again before each write: a person's Esc in a pause closes the box, and the
        // words and Return would reach the agent's prompt as a message from nobody.)
        sess.write_input(b"\t".to_vec()).map_err(|_| "its terminal took no keys")?;
        // (On the engine's clock: a person's key meanwhile is what it waits for.)
        self.pause_on_clock(300, WAIT_AFTER_TAB);
        if persons() {
            return Err("it was stopped after its Tab, before its words: the box stands with its words field open");
        }
        sess.write_input(KEPT_NO_WORDS.as_bytes().to_vec()).map_err(|_| "its terminal took no keys")?;
        pause(200);
        if persons() {
            return Err("it was stopped after its words, before its Return: they stand typed and unsent");
        }
        sess.write_input(b"\r".to_vec()).map_err(|_| "its terminal took no keys")?;
        Ok(())
    }

    /// Whether the box Auto Approve is about to answer still stands, read again just before
    /// its keys: the same box (by its screen's key), of a tool call (no folder's trust), and
    /// still its hook's request `ask` (but Antigravity's, read from its screen alone:
    /// `CliKind::boxes_answered_from_screen`). Anything else: no key.
    pub(super) fn box_still(&self, ag: &StoredAgent, sess: &olo_armada_pty::PtySession, box_: &ApprovalBox, ask: Option<u64>) -> bool {
        let Some(again) = visible_tool(ag.manifest.cli, &sess.active_screen_text(), &ag.state) else { return false };
        if box_.screen_key.is_empty() || again.screen_key != box_.screen_key {
            return false;
        }
        if ag.manifest.cli.boxes_answered_from_screen() {
            return true;
        }
        let key = (ag.manifest.tree_id.clone(), ag.manifest.handle.clone());
        let now = self.clock_at();
        matches!(self.run_hooks(&key, |run| run.match_box(again.command.as_deref(), &again.summary, now)), Some(super::hooks::BoxMatch::Hook { ask: a, .. }) if Some(a) == ask)
    }

    /// Whether the watch keeps `key`'s box `approval_id` quiet: Auto Approve counts down
    /// over it, as the watch's last look judged (`oa watch` lists only the boxes raised).
    pub(super) fn kept_quiet(&self, key: &(String, String), approval_id: &str) -> bool {
        self.quiet_boxes.lock().unwrap_or_else(|e| e.into_inner()).get(key).is_some_and(|id| id == approval_id)
    }

    /// Every countdown of `key`'s agent gone (Auto Approve turned off, its run ended or
    /// started again): a hook held is let go with no answer.
    pub(super) fn auto_answer_forget(&self, key: &(String, String)) {
        if self.auto_answers.lock().unwrap_or_else(|e| e.into_inner()).remove(key).is_some() {
            self.auto_answer_wake.notify_all();
        }
    }
}

/// Whether `sess` shows `asked`, a tool call's box of an agent of harness `cli` whose record
/// is `state`, still, read again now: by its key, where it was read with one; else any tool
/// call's box. (`approve`'s, before its keys: one answered, or another raised in its place,
/// since its record was read is never typed into.)
pub(super) fn box_on_screen(cli: olo_armada_proto::CliKind, sess: &olo_armada_pty::PtySession, state: &olo_armada_proto::AgentState, asked: &olo_armada_proto::ApprovalBox) -> bool {
    visible_tool(cli, &sess.active_screen_text(), state).is_some_and(|shown| asked.screen_key.is_empty() || shown.screen_key == asked.screen_key)
}

/// Claude can redraw an approval over several frames. The watch keeps
/// its banner, but a retained box cannot authorize a key.
fn visible_tool(cli: olo_armada_proto::CliKind, screen: &str, state: &olo_armada_proto::AgentState) -> Option<ApprovalBox> {
    use olo_armada_proto::{AgentState, CliKind};
    let prior = if cli == CliKind::Claude && matches!(state, AgentState::WaitingApproval(_)) { &AgentState::Working } else { state };
    let AgentState::WaitingApproval(shown) = super::classify_screen(cli, screen, prior).0 else { return None };
    (shown.tool.as_deref() != Some(crate::harness::TRUST_TOOL)).then_some(shown)
}

/// Whether `sess` shows the box `screen_key` still: a tool call's, never a folder's trust
/// nor a dialog of another kind.
fn same_box(cli: olo_armada_proto::CliKind, sess: &olo_armada_pty::PtySession, state: &olo_armada_proto::AgentState, screen_key: &str) -> bool {
    let (again, _) = super::classify_screen(cli, &sess.active_screen_text(), state);
    matches!(&again, olo_armada_proto::AgentState::WaitingApproval(b)
        if b.tool.as_deref() != Some(crate::harness::TRUST_TOOL) && !screen_key.is_empty() && b.screen_key == screen_key)
}

#[cfg(test)]
mod tests {
    use super::box_on_screen;
    use crate::engine::tests::{SHOWS, ask, bash_box, show, test_engine, until, with_fake_claude};
    use crate::harness::classify_screen;
    use olo_armada_proto::{AgentState, CallerContext, CliKind, Request};

    #[test]
    fn a_kept_approval_cannot_send_keys_during_a_redraw() {
        let (engine, dir) = test_engine();
        let work = with_fake_claude(&engine, &dir, SHOWS, Default::default(), vec![]);
        let caller = CallerContext::operator();
        let started = ask(&engine, &caller, Request::AgentStart { tree_id: "site".into(), handle: "b-1".into() });
        assert!(started.ok, "{:?}", started.error);
        let sess = engine.ptys.get("site", "b-1").unwrap();
        let menu = bash_box("make check");
        show(&work, 0, &menu);
        until("the tool choices", 30, &|| sess.active_screen_text().contains("Tab to amend"));
        let cli = CliKind::Claude;
        let prior = classify_screen(cli, &sess.active_screen_text(), &AgentState::Working).0;
        let AgentState::WaitingApproval(asked) = &prior else { panic!("{prior:?}") };
        let live = || box_on_screen(cli, &sess, &prior, asked);
        assert!(live());
        // The banner can hold the previous choice through a redraw.
        // An answer still requires the choices in the terminal.
        show(&work, 1, "Redrawing");
        until("the redraw", 30, &|| sess.active_screen_text().contains("Redrawing"));
        assert_eq!(classify_screen(cli, &sess.active_screen_text(), &prior).0, prior);
        assert!(!live());
        show(&work, 2, &format!("{menu}\n  1 to review · 2 to send · 0 to dismiss\n────────\n❯ "));
        until("the feedback offer", 30, &|| sess.active_screen_text().contains("0 to dismiss"));
        assert!(!live());
        // The same command and all its choices can be in a pasted draft.
        show(&work, 3, &format!("────────\n❯ Explain this menu\n{menu}────────\n  ? for shortcuts"));
        until("the pasted menu", 30, &|| sess.active_screen_text().contains("? for shortcuts"));
        let mut legacy = asked.clone();
        legacy.screen_key.clear();
        assert!(!live() && !box_on_screen(cli, &sess, &prior, &legacy));
        show(&work, 4, &menu);
        until("the current approval", 30, &|| live());
        let _ = ask(&engine, &caller, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false });
    }
}
