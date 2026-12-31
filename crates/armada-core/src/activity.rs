//! A tree's Activity, the daemon's side ([`olo_armada_proto::activity`]): its list, read
//! from the tree's events and what each is about now, and each person's marks; and the pin
//! events it is made of, a pin's changes written at most once a minute.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::time::{Duration, Instant};

use olo_armada_proto::activity::{
    ACTIVITY_PAGE_MAX, ACTIVITY_REACH, ActivityCounts, ActivityDetail, ActivityFind, ActivityFound, ActivityItem, ActivityKind, ActivityPage, ActivityReading, ActivityShowing, ActivityShown,
    ActivitySort, ActivitySortBy, ActivityState, ActivityTarget, ActivityWording, DetailAnswer, DetailAnsweredBy, DetailAttachedFile, DetailNote, DetailPinPress, DetailTool, DetailUnknownScreen,
    FIND_MOST, NEWS_MAX, PersonNamed, PinCounted, SHOW_MOST, act,
};
use olo_armada_proto::replies::REPLIES_WIRE;
use olo_armada_proto::{AgentState, ArmadaEvent, AuthLevel, CallerContext, EventKind, KnownBy, PEOPLE_ITEMS_WIRE, PinInfo, PinUpdate, Request, ResponseData, ServerPush, WaitState, now_ms};
use olo_sync::{Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::ArmadaEngine;
use super::access::Who;
use super::replies::{MayRead, words_in_line};
use crate::db::{ActRow, AgentNow, FindIn, PinEvent, PinMark};

/// A pin's changes are written as one event at most this often: the first at once, the rest
/// counted and written when this has passed since the last.
pub const PIN_CHANGES_EVERY: Duration = Duration::from_secs(60);

/// A tree's pins are pushed to the apps at most this often: the first change at once, the
/// newest of the rest when this has passed. (A pin changed ten times a second pushed every
/// pin of its tree to every app as often, and a subscriber whose queue fills is let go.)
pub const PINS_PUSHED_EVERY: Duration = Duration::from_secs(1);

/// How many numbers a run of the daemon has for each pin's changes: more than it will ever
/// count, and few enough that JSON holds those of two million runs exactly.
const A_RUN: u64 = 1 << 32;

/// The daemon's runs that gave numbers, counted in its database ([`crate::db::Db::count_meta`]).
const PIN_NUMBER_RUNS: &str = "pin_number_runs";

/// What a test has done as a pin's changes are about to be written ([`PinChanges`]): told its
/// name.
#[cfg(test)]
type OnTaken = Box<dyn FnOnce(&str) + Send>;
/// What a test has done as a person's marks have come, or a pin's change has, and have no
/// turn yet; as those marks have it; or as an answer to a person is made.
#[cfg(test)]
type OnCame = Box<dyn FnOnce() + Send>;

/// What waits on pins: changes not yet written (and when each pin's were last), and pushes
/// held for their second's end.
#[derive(Default)]
pub(crate) struct PinChanges {
    // Count requests before the writer combines them into one push.
    #[cfg(test)]
    pub(super) push_requests: std::sync::atomic::AtomicUsize,
    /// Done once as what waits of a pin is next about to be written: told the pin.
    #[cfg(test)]
    taken: Mutex<Option<OnTaken>>,
    /// Done once as a person's marks next come, before they ask for their turn.
    #[cfg(test)]
    came: Mutex<Option<OnCame>>,
    /// Done once as a person's marks next have their turn, before they are put on anything.
    #[cfg(test)]
    turned: Mutex<Option<OnCame>>,
    /// Done once as a person's look next has read the rows it is on, before it is put on them.
    #[cfg(test)]
    looks: Mutex<Option<OnCame>>,
    /// Done once as a list next has its turn, before it reads.
    #[cfg(test)]
    lists: Mutex<Option<OnCame>>,
    /// Done once as a pin's change is next told of, before it is counted or written.
    #[cfg(test)]
    changed: Mutex<Option<OnCame>>,
    /// Done once as a person's answer is next made, before it is given.
    #[cfg(test)]
    made: Mutex<Option<OnCame>>,
    /// How many wait for their turn: marks, lists and changes to be written.
    #[cfg(test)]
    waits: std::sync::atomic::AtomicUsize,
    /// Held while counted changes are written as events, and while a person's marks are put on
    /// them: a mark finds each change either counted or written, never on its way between the
    /// two, where it was marked in neither. Held to read while a list reads both, so it has each
    /// change too, and a mark put on it is on none it left out. Taken before `pending`, with
    /// none of the engine's locks held but `pin_writes`, which is taken before it.
    turn: RwLock<()>,
    /// The turn is had alone ([`PinChanges::turn`]): no list is being read.
    alone: std::sync::atomic::AtomicBool,
    /// How many answers to people were begun ([`Answer`]).
    answers: std::sync::atomic::AtomicU64,
    pending: Mutex<Waiting>,
    /// Held from a project's pins being read, to tell its apps of them, till those are told, so
    /// that nothing read before is told after it. Taken after `pin_writes` and `turn`, where
    /// they are held too, and before `pending`.
    telling: Mutex<()>,
    /// Held from the host's projects being read, to tell every app of them, till they are told:
    /// the last told are the last read. Taken after `telling`, where that is held too.
    pub(super) telling_projects: Mutex<()>,
    /// A person's marks are done: the next to have come may ask for their turn.
    marked: Condvar,
    /// Something newly waiting: the writer's next time may be sooner.
    woken: Condvar,
    /// The writer is there ([`ArmadaEngine::ensure_pin_writer`]).
    writer: std::sync::atomic::AtomicBool,
    retry_writer: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_writer: std::sync::atomic::AtomicBool,
    /// Between a project's pins' numbers and the pins themselves, as they are read
    /// ([`ArmadaEngine::counted_pins`]), and as those are about to be told (`told`).
    #[cfg(test)]
    pub(super) numbers_hold: super::deliver::AgentHold,
    /// As what was done of a pin is about to be recorded, by its tree and name.
    #[cfg(test)]
    pub(super) record_hold: super::deliver::AgentHold,
}

/// The numbers this run of the daemon gives what is done of pins
/// ([`PinCounted`](olo_armada_proto::activity::PinCounted)): one row of them for every pin, so
/// that a pin's next is past every one it has had, whatever is still kept of those. The
/// daemon's runs have [`A_RUN`] each, so one that ended without writing what it had counted
/// gave none that the next one gives.
#[derive(Default)]
struct Numbers {
    /// The highest given; 0 till this run is counted ([`PinChanges::ready`]): it gives none till
    /// it is.
    last: u64,
}

impl Numbers {
    /// Whether it gives any.
    fn ready(&self) -> bool {
        self.last > 0
    }

    /// The last of the next `n`.
    fn next(&mut self, n: usize) -> u64 {
        self.last += n as u64;
        self.last
    }

    /// The one after `to`, the last a pin has.
    fn after(&mut self, to: u64) -> u64 {
        self.last = self.last.max(to + 1);
        to + 1
    }
}

#[derive(Default)]
struct Waiting {
    updating: HashMap<(String, String), Updating>,
    numbers: Numbers,
    /// Each pin's, by tree and name.
    counted: HashMap<(String, String), Pending>,
    /// Each tree's pins last pushed then, and whether a push is held for that second's end.
    pushed: HashMap<String, Pushed>,
    /// Changes written before an answer that had read them ended, by the answer: the event whose
    /// row each was read on, and its own. They are said to have been on it if the answer gives
    /// that row ([`Answer::given`]).
    unsaid: HashMap<u64, Vec<(u64, u64)>>,
    /// Those an answer gave a person on another event's row, which their events don't say yet:
    /// that event, and each one's own ([`ArmadaEngine::say_shown`]). A reference to the row
    /// finds them here till then ([`ArmadaEngine::pin_run_shown`]).
    shown: BTreeSet<(u64, u64)>,
    /// People's marks not put on yet ([`PinChanges::marks_turn`]), by number, in the order
    /// they came (`marks`, the last).
    marking: BTreeMap<u64, Marking>,
    marks: u64,
    /// What changed and no app has been told of: what couldn't be read to tell of it, and the
    /// threads whose comments agents were given, till those are told.
    untold: HashMap<Untold, Debt>,
    /// These messages have already reached their destination or been
    /// refused. Retry only the database writes.
    receipts: Vec<(Instant, Receipt)>,
    /// What is going on now, by the number it began as: something being read to tell of it, or
    /// (none) messages being confirmed given ([`ArmadaEngine::confirmed_given`]).
    under_way: BTreeMap<u64, Option<Untold>>,
    /// What was told since the first of those began, and the last number it was read under.
    told: HashMap<Untold, u64>,
    /// How many of each tree's pins wanted the person as the apps were last told, or are to be
    /// ([`Untold::Projects`]).
    wanting: HashMap<String, usize>,
}

/// `person`'s marks on events `seqs` of `tree`, waiting for their turn or in it.
struct Marking {
    tree: String,
    person: String,
    seqs: BTreeSet<u64>,
    /// How far the person had been shown each pin's changes, by name, where the marks say so
    /// ([`PinCounted`]): the marks are on none after that but the person's own, and on none of a
    /// pin they don't name.
    counted_to: Option<HashMap<String, u64>>,
    /// Where they don't say: the pins someone else changed since the marks came, or since the
    /// lists before them, by name, and how many changes were counted before the first of those.
    /// The marks are on none from it on.
    since: HashMap<String, usize>,
    /// The first event those were written as, by pin.
    past: HashMap<String, u64>,
}

impl Marking {
    /// How many of `counts`, from the first, the marks are on: the changes pin `name`'s row is
    /// said with.
    fn on(&self, name: &str, counts: &Counts) -> usize {
        let n = counts.made.len();
        match &self.counted_to {
            Some(shown) => {
                let after = counts.to.map_or(u64::MAX, |to| to.saturating_sub(shown.get(name).copied().unwrap_or(0)));
                counts.made.seen_with_own(n.saturating_sub(usize::try_from(after).unwrap_or(usize::MAX)), &self.person)
            }
            None => self.since.get(name).map_or(n, |since| n.min(*since)),
        }
    }
}

enum Receipt {
    Given { tree: String, ids: Vec<String> },
    Refused { tree: String, pin: String, comment: (u64, u64), to: String, why: String },
}

/// What the apps are told of, each by itself.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Untold {
    /// The thread of tree `0`'s pin `1`.
    Thread(String, String),
    /// The host's projects.
    Projects,
}

impl std::fmt::Display for Untold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Untold::Thread(tree, name) => write!(f, "the comments on pin `{name}` of project `{tree}`"),
            Untold::Projects => write!(f, "the host's projects"),
        }
    }
}

/// What no app has been told of yet.
#[derive(Clone, Copy)]
struct Debt {
    /// When the pin writer reads it.
    due: Instant,
    /// The number it changed before ([`Db::pin_threads_said`]): it is owed till it is told as it
    /// was read under a later one.
    ///
    /// [`Db::pin_threads_said`]: crate::db::Db::pin_threads_said
    as_of: u64,
}

/// A pin's ask for the person, said by [`ArmadaEngine::pin_asked`]: its id (Activity's
/// item while it stands), its words, and what the pin waits on where the ask tells of that
/// (none: its agent's `--attention`).
pub(crate) struct PinAsk {
    pub(crate) ask_id: String,
    pub(crate) why: String,
    pub(crate) waits: Option<olo_armada_proto::PinWaitsOn>,
}

struct Updating {
    owner: String,
    report: PinUpdate,
    until: Instant,
}

impl Waiting {
    // The writer reads the whole project once, even when several reports expire together.
    fn queue_pins(&mut self, tree: &str) {
        let p = self.pushed.entry(tree.to_owned()).or_insert_with(|| Pushed { at: Instant::now() - PINS_PUSHED_EVERY, held: false, unread: false });
        (p.held, p.unread) = (true, false);
    }

    /// A change of `pin` by `by` comes after the `counted` its row is said with: the marks
    /// waiting are on none from it on, unless it is their person's own.
    fn comes(&mut self, pin: &(String, String), by: &Actor, counted: usize) {
        for m in self.marking.values_mut().filter(|m| m.tree == pin.0 && by.person.as_deref() != Some(m.person.as_str())) {
            m.since.entry(pin.1.clone()).or_insert(counted);
        }
    }

    /// The changes on pin `pin`'s item are written: `rows`, how many of them each event goes to,
    /// from the first, and the event. What an answer gave a person as they were written is said to
    /// have been on its row now (`was_on`: what the events say already), and what one still being
    /// made read, once it is given. A mark on the item is on those it came after too, and is on
    /// none counted after these where it came before some of them.
    fn on_events(&mut self, pin: &(String, String), rows: &[(usize, u64)], was_on: &BTreeMap<u64, usize>) {
        let Waiting { counted, marking, shown, unsaid, .. } = self;
        let Some(&(n, _)) = rows.last() else { return };
        let Some((p, item)) = counted.get(pin).and_then(|p| Some((p, p.on_item()?))) else { return };
        for (on, given) in &item.on {
            let said = was_on.get(on).copied().unwrap_or(0);
            shown.extend(rows.iter().filter(|(to, _)| *to > said && to <= given).map(|(_, seq)| (*on, *seq)));
        }
        for (answer, first) in &item.answering {
            unsaid.entry(*answer).or_default().extend(rows.iter().filter(|(to, _)| *to <= first.n).map(|(_, seq)| (first.on, *seq)));
        }
        for m in marking.values_mut().filter(|m| m.tree == pin.0) {
            let on = m.on(&pin.1, item);
            let on = if m.counted_to.is_some() { on } else { on.min(item.listed()) };
            if p.is_on(&m.seqs) {
                m.seqs.extend(rows.iter().filter(|(to, _)| *to <= on).map(|(_, seq)| *seq));
            }
            // (Their own is no news to them, whenever they made it.)
            let mut from = 0;
            let news = rows.iter().find(|(to, _)| {
                let from = std::mem::replace(&mut from, *to);
                *to > on && item.made.seen_with_own(from, &m.person) < *to
            });
            if let Some((_, seq)) = news {
                m.past.entry(pin.1.clone()).or_insert(*seq);
            }
            if let Some(since) = m.since.get_mut(&pin.1) {
                *since = since.saturating_sub(n);
            }
        }
    }

    /// Whether other than before of `tree`'s `pins` want the person: the project's row in each
    /// app says how many, so the projects are told again. The first count since the daemon
    /// started, 0 too, is taken for another: what the apps have may be from before that.
    fn wanting_changed(&mut self, tree: &str, pins: &[PinInfo]) -> bool {
        let wanting = pins.iter().filter(|p| p.wants_person()).count();
        self.wanting.insert(tree.to_owned(), wanting) != Some(wanting)
    }

    /// A reading of `what` begins, to tell of it; or (none) messages are about to be confirmed
    /// given, and which pins' threads that changes isn't known before. The number it begins as.
    fn begun(&mut self, db: &crate::db::Db, what: Option<&Untold>) -> u64 {
        let began = db.pin_threads_said();
        self.under_way.insert(began, what.cloned());
        began
    }

    /// What began as number `began` has ended. What was told is remembered only as long as
    /// something that began before it may still find it owed.
    fn ended(&mut self, began: u64) {
        self.under_way.remove(&began);
        match self.under_way.first_key_value() {
            Some((&oldest, _)) => self.told.retain(|_, said| *said > oldest),
            None => self.told.clear(),
        }
    }

    /// `what` changed before number `as_of`: owed, unless it has been told as it was read after
    /// that. The writer reads it at `due`, or sooner, where it was to already: what is new of it
    /// doesn't wait for the rest of the minute after which the writer tries again what it couldn't
    /// read.
    fn owe(&mut self, what: &Untold, as_of: u64, due: Instant) {
        if self.told.get(what).is_none_or(|&said| said < as_of) {
            let owed = self.untold.entry(what.clone()).or_insert(Debt { due, as_of });
            (owed.as_of, owed.due) = (owed.as_of.max(as_of), owed.due.min(due));
        }
    }

    /// `what` was told as it was read under number `said`: owed no more, unless it changed after
    /// that.
    fn was_told(&mut self, what: &Untold, said: u64) {
        let last = self.told.entry(what.clone()).or_insert(said);
        *last = said.max(*last);
        if self.untold.get(what).is_some_and(|owed| owed.as_of < said) {
            self.untold.remove(what);
        }
    }

    /// The reading of `what` that began as number `began` couldn't be made: the writer reads it
    /// after `again`, or sooner, where it was to already and that hasn't passed. (In a second,
    /// where it has changed since that began: this wasn't a try at what is new.) Each thing that
    /// can't be read has a time of its own, which nothing else that fails moves.
    fn not_read(&mut self, what: &Untold, began: u64, again: Duration) {
        let now = Instant::now();
        let changed = self.untold.get(what).is_some_and(|owed| owed.as_of > began);
        let due = now + if changed { PINS_PUSHED_EVERY } else { again };
        if let Some(owed) = self.untold.get_mut(what).filter(|owed| owed.due <= now) {
            owed.due = due;
        }
        self.owe(what, began, due);
    }

    /// Whether `what` is owed (`due_by`: and its time has come) and nobody is reading it. Whoever
    /// is may tell of it: it is looked at again in a second.
    fn may_be_read(&mut self, what: &Untold, due_by: Option<Instant>) -> bool {
        let read = self.under_way.values().any(|one| one.as_ref() == Some(what));
        let Some(owed) = self.untold.get_mut(what).filter(|owed| due_by.is_none_or(|now| owed.due <= now)) else { return false };
        let now = Instant::now();
        if read && owed.due <= now {
            owed.due = now + PINS_PUSHED_EVERY;
        }
        !read
    }
}

struct Pushed {
    at: Instant,
    held: bool,
    /// Held since the pins couldn't be read as they were to be pushed, `at`.
    unread: bool,
}

impl Pushed {
    /// When the push held is made: the pins not read then are read again in a minute, as what
    /// couldn't be written of one is written.
    fn due(&self) -> Instant {
        self.at + if self.unread { PIN_CHANGES_EVERY } else { PINS_PUSHED_EVERY }
    }
}

/// What of a pin waits to be written: what was counted in its minute, and what one request more
/// did, where that couldn't be written ([`ArmadaEngine::pin_writable`]).
struct Pending {
    /// What was done of it was last written then, or tried.
    written: Instant,
    /// Whether it couldn't be, that last time.
    failed: bool,
    /// The event on whose row a list shows the changes since, till something else is done of the
    /// pin ([`Pending::on_item`]): the `PinChanged` written last. None where that isn't known:
    /// they are on the pin's newest as the next list reads it ([`ArmadaEngine::counting`]).
    last_seq: Option<u64>,
    /// The events those were on before, where they couldn't be written and retention had taken
    /// the one they were on, or the host couldn't read which is the pin's newest: never
    /// `last_seq`. A mark on one of these is on them too.
    were_on: HashSet<u64>,
    /// Who has `last_seq`'s row archived. A change someone else makes is not counted on it:
    /// it is written at once, and brings the row back for them. None where the host couldn't
    /// read that: no change is counted then.
    archived: Option<HashSet<String>>,
    /// What was done of it that couldn't be written, in its order: written before `counts`.
    owed: Vec<Owed>,
    /// Changes since, not yet written.
    counts: Counts,
}

enum Owed {
    /// Changes, and then something else.
    Changes(Counts),
    /// What else was done.
    Done(Done),
}

/// What was done of a pin other than a change of what it shows ([`ArmadaEngine::pin_event`]).
struct Done {
    kind: EventKind,
    by: Actor,
    summary: String,
    payload: serde_json::Value,
    /// Its number, once it is given one: what is done of the pin's source has it only where the
    /// pin has none ([`PinEvent::to`]).
    to: Option<u64>,
}

/// Changes of a pin counted together. Each stays here till it is written, while others come
/// after it.
#[derive(Default)]
struct Counts {
    made: Made,
    /// The newest change's number, one more for each ([`PinCounted`]), and the pin's while
    /// there are none: none where this run of the daemon has given it none ([`Numbers`]).
    to: Option<u64>,
    /// The marks people put on their row while they were counted on it (the list shows them
    /// there): theirs on the events they are written as, so what a person has seen is no news
    /// to them. A change after is.
    marked: Marks,
    /// The events on whose rows a person was given them while they were counted, and how many of
    /// them, from the first: where a reference copied then leads (`shown_on` in the events they
    /// are written as).
    on: BTreeMap<u64, usize>,
    /// How many of them were counted before one that no list has had: it was counted while
    /// none could be read, and no person has been given the row since ([`Self::given`]).
    unlisted: Option<usize>,
    /// What the answers being made to people have read of them that no person was given on that
    /// row before, by the answer ([`Answer`]).
    answering: HashMap<u64, First>,
}

impl Pending {
    fn new(counts: Counts) -> Pending {
        Pending { written: Instant::now(), failed: false, last_seq: None, were_on: HashSet::new(), archived: Some(HashSet::new()), owed: Vec::new(), counts }
    }

    fn waits(&self) -> bool {
        !self.owed.is_empty() || !self.counts.made.is_empty()
    }

    /// Whether what is done of it now is counted: less than a minute since the last was written.
    fn counts_on(&self, now: Instant) -> bool {
        now.duration_since(self.written) < PIN_CHANGES_EVERY
    }

    /// Whether a change made at `now` by `by` is one to count.
    fn counts_of(&self, now: Instant, by: &Actor) -> bool {
        self.counts_on(now) && self.archived.as_ref().is_some_and(|who| who.iter().all(|who| by.person.as_deref() == Some(who.as_str())))
    }

    /// The changes counted on the item of the event `last_seq`, where the list shows them and a
    /// person's marks on it are on them too: those before anything else was done of the pin.
    fn on_item(&self) -> Option<&Counts> {
        let counts = match self.owed.first() {
            None => &self.counts,
            Some(Owed::Changes(counts)) => counts,
            Some(Owed::Done(_)) => return None,
        };
        Some(counts).filter(|counts| !counts.made.is_empty())
    }

    /// [`Self::on_item`], to be marked or given.
    fn on_item_mut(&mut self) -> Option<&mut Counts> {
        let counts = match self.owed.first_mut() {
            None => &mut self.counts,
            Some(Owed::Changes(counts)) => counts,
            Some(Owed::Done(_)) => return None,
        };
        Some(counts).filter(|counts| !counts.made.is_empty())
    }

    /// Those are on event `on` from here on.
    fn be_on(&mut self, on: u64) {
        self.last_seq = Some(on);
        self.were_on.remove(&on);
    }

    /// Whether one of events `seqs` is the one they are on, or one they were on before. (An
    /// answer never says which they are on: by its end some may have been written, or the event
    /// gone.)
    fn is_on(&self, seqs: &BTreeSet<u64>) -> bool {
        self.last_seq.iter().chain(&self.were_on).any(|on| seqs.contains(on))
    }

    /// A person was given the pin's row with the `first` of them.
    fn given(&mut self, first: First) {
        let theirs = self.is_on(&BTreeSet::from([first.on]));
        if let Some(counts) = self.on_item_mut() {
            counts.given(first, theirs);
        }
    }

    /// A number given to all that waits and has none, in its order: `numbers` has some to give.
    /// The pin's is then the highest of them, so that a change made after they couldn't be
    /// written is numbered past them all.
    fn numbered(&mut self, numbers: &mut Numbers) {
        let mut last = self.counts.to;
        for owed in &mut self.owed {
            let to = match owed {
                Owed::Changes(counts) => *counts.to.get_or_insert_with(|| numbers.next(counts.made.len())),
                Owed::Done(done) => *done.to.get_or_insert_with(|| numbers.next(1)),
            };
            // (What is done of its source has the pin's, which is no higher for it.)
            if !matches!(owed, Owed::Done(Done { kind: EventKind::PinSourceSet | EventKind::PinSourceOff, .. })) {
                last = last.max(Some(to));
            }
        }
        self.counts.to = if self.counts.made.is_empty() { last } else { self.counts.to.or_else(|| Some(numbers.next(self.counts.made.len()))) };
    }

    /// All that waits of the pin `name`, in its order, as it is written once it is `numbered`.
    /// Those on its item come first, cut where `marks`, waiting to be put on them, end: how many
    /// of them each of those events goes to, from the first.
    fn events(&self, name: &str, marks: Vec<usize>) -> (Vec<PinEvent>, Vec<usize>) {
        let ends = self.on_item().map_or_else(Vec::new, |counts| counts.ends(marks));
        let mut first = Some(ends.clone()).filter(|ends| !ends.is_empty());
        let mut of = |counts: &Counts| changed_events(name, counts, first.take().unwrap_or_else(|| counts.ends(Vec::new())));
        let mut events: Vec<PinEvent> = Vec::new();
        for owed in &self.owed {
            match owed {
                Owed::Changes(counts) => events.extend(of(counts)),
                Owed::Done(Done { kind, by, summary, payload, to }) => events.extend(to.map(|to| PinEvent {
                    kind: *kind,
                    agent_id: by.agent_id.clone(),
                    handle: by.handle.clone(),
                    summary: summary.clone(),
                    payload: by.said_in(payload.clone()),
                    to,
                    marks: Vec::new(),
                })),
            }
        }
        events.extend(of(&self.counts));
        (events, ends)
    }
}

impl Counts {
    /// How many of them a list may have had.
    fn listed(&self) -> usize {
        self.unlisted.unwrap_or(self.made.len())
    }

    /// One more, `title` by `by`, and whether a list may have it yet. Whether the apps are to
    /// hear of it: the first counted since the row was written, one by another than who made the
    /// last or under another title (the row says those, and a search finds it by them), or the
    /// first by anyone else after a person saw every one. A person who had, making this one,
    /// still has: their own is no news to them.
    fn add(&mut self, title: &str, by: Actor, listed: bool) -> bool {
        let n = self.made.len();
        if !listed {
            self.unlisted = Some(self.listed());
        }
        let mut news = self.made.last().is_none_or(|(last, was)| !last.is(&by) || was != title);
        for (person, m) in self.marked.iter_mut().filter(|(_, m)| m.seen == Some(n)) {
            if by.person.as_deref() == Some(person.as_str()) {
                m.seen = Some(n + 1);
            } else {
                news = true;
            }
        }
        // (So on a row they keep unread: the pin has its dot again for what someone else made.)
        news |= self.marked.iter().any(|(person, m)| m.looked > 0 && self.made.seen_with_own(m.looked, person) == n && by.person.as_deref() != Some(person.as_str()));
        self.made.add(now_ms(), title, by);
        news
    }

    /// A person was given the `first` of them on that event's row: a list has had those, where
    /// it is the row they are on (`theirs`), or were on before.
    fn given(&mut self, first: First, theirs: bool) {
        if theirs {
            self.unlisted = self.unlisted.map(|listed| listed.max(first.n)).filter(|listed| *listed < self.made.len());
        }
        let on = self.on.entry(first.on).or_default();
        *on = first.n.max(*on);
    }

    /// Where each event they are written as ends, each counted from the first of them: at the
    /// last, and before that wherever someone has seen or archived up to, and where one of
    /// `marks`, still waiting, ends, so a row's count is of what each person hasn't seen, as it
    /// was while they were counted. What a person made first is apart from what anyone else made
    /// after, for their own is no news to them; and so it is after as many as each list had, or
    /// has that is still being made, where a mark that comes ends. And those a person was given
    /// on one event's row are apart from the rest: a reference to that row is of them alone.
    fn ends(&self, marks: Vec<usize>) -> Vec<usize> {
        let n = self.made.len();
        let had: Vec<usize> = std::iter::once(self.listed()).chain(self.answering.values().map(|first| first.n)).collect();
        let own: Vec<usize> = std::iter::once(0).chain(had.iter().copied()).filter_map(|had| self.made.own_from(had)).collect();
        let marked = self.marked.values().flat_map(|m| [m.seen.unwrap_or(0), m.archived]);
        let mut ends: Vec<usize> = marks.into_iter().chain(marked).chain(self.on.values().copied()).chain(had).chain(own).filter(|&k| k > 0 && k < n).collect();
        ends.extend((n > 0).then_some(n));
        ends.sort_unstable();
        ends.dedup();
        ends
    }

    /// The first `n` of them are written: what is left is counted from there.
    fn written(&mut self, n: usize) {
        if n >= self.made.len() {
            *self = Counts { to: self.to, ..Counts::default() };
            return;
        }
        self.made.at.drain(..n);
        let from_there = |from: usize| from.saturating_sub(n);
        self.made.by = after(std::mem::take(&mut self.made.by), n);
        self.made.titles = after(std::mem::take(&mut self.made.titles), n);
        self.marked.retain(|_, m| {
            // (Kept unread, their event is by now, and what comes after it with it.)
            *m = Mark { seen: m.seen.map(from_there).filter(|seen| *seen > 0), archived: from_there(m.archived), unread: false, looked: from_there(m.looked) };
            m.seen.is_some() || m.archived > 0 || m.looked > 0
        });
        self.on.retain(|_, given| {
            *given = from_there(*given);
            *given > 0
        });
        self.unlisted = self.unlisted.map(from_there);
        self.answering.clear();
    }
}

/// What holds from each of some changes on (`from`, counted from the first), once the first `n`
/// of them are gone.
fn after<T>(from: Vec<(usize, T)>, n: usize) -> Vec<(usize, T)> {
    let mut left: Vec<(usize, T)> = Vec::with_capacity(from.len());
    for (from, what) in from {
        if from <= n {
            left.clear();
        }
        left.push((from.saturating_sub(n), what));
    }
    left
}

/// What an answer read of a pin's counted changes, some of which no person was given on that row
/// before: the first `n` of them, on event `on`'s row.
#[derive(Clone, Copy)]
struct First {
    on: u64,
    n: usize,
}

/// An answer being made to a person, a list or what `show` says ([`ArmadaEngine::begin_answer`]).
/// What it has read of a pin's counted changes is kept with them, whether they are counted still
/// ([`Counts::answering`]) or written by then ([`Waiting::unsaid`]). Till it is given, or dropped
/// with nothing given, those made since are written apart from what it read.
struct Answer<'a> {
    engine: &'a ArmadaEngine,
    n: u64,
    /// The pins it read any of, by tree and name.
    read: Vec<(String, String)>,
}

impl Answer<'_> {
    /// The person was given what is on the rows of `events`: what the answer read of a pin's
    /// counted changes is listed where it is on one of these, and said to have been on that
    /// row. A row read and left out lets no mark of theirs take what they haven't seen, and no
    /// reference to it shows that.
    fn given(mut self, events: impl Iterator<Item = u64>) {
        #[cfg(test)]
        {
            let made = self.engine.pin_changes.made.lock().unwrap().take();
            if let Some(f) = made {
                f();
            }
        }
        if !self.read.is_empty() {
            self.ends(&events.collect());
        }
    }

    /// It has ended, once: with the rows of `given`.
    fn ends(&mut self, given: &HashSet<u64>) {
        let read = std::mem::take(&mut self.read);
        if read.is_empty() {
            return;
        }
        let was_given = |on: u64| given.contains(&on);
        let mut pending = self.engine.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        for pin in &read {
            if let Some(p) = pending.counted.get_mut(pin)
                && let Some(first) = p.on_item_mut().and_then(|counts| counts.answering.remove(&self.n)).filter(|first| was_given(first.on))
            {
                p.given(first);
            }
        }
        let written = pending.unsaid.remove(&self.n).unwrap_or_default();
        pending.shown.extend(written.into_iter().filter(|(on, _)| was_given(*on)));
        drop(pending);
        self.engine.say_shown();
    }
}

impl Drop for Answer<'_> {
    fn drop(&mut self) {
        self.ends(&HashSet::new());
    }
}

/// Changes of a pin in a row, the oldest first: when each came, and who made them and under
/// which title, each from which one on.
#[derive(Clone, Debug, Default)]
struct Made {
    at: Vec<i64>,
    by: Vec<(usize, Actor)>,
    titles: Vec<(usize, String)>,
}

impl Made {
    fn len(&self) -> usize {
        self.at.len()
    }

    fn is_empty(&self) -> bool {
        self.at.is_empty()
    }

    fn add(&mut self, at: i64, title: &str, by: Actor) {
        if self.by.last().is_none_or(|(_, last)| *last != by) {
            self.by.push((self.at.len(), by));
        }
        if self.titles.last().is_none_or(|(_, last)| last != title) {
            self.titles.push((self.at.len(), title.to_owned()));
        }
        self.at.push(at);
    }

    /// Who made the last, and under which title.
    fn last(&self) -> Option<(&Actor, &str)> {
        Some((&self.by.last()?.1, &self.titles.last()?.1))
    }

    /// Who made those in `part`, in order, each once for as many as they made in a row.
    fn by_in(&self, part: Range<usize>) -> impl DoubleEndedIterator<Item = &Actor> {
        let until = |i: usize| self.by.get(i + 1).map_or(self.at.len(), |(next, _)| *next);
        self.by.iter().enumerate().filter(move |(i, (from, _))| *from < part.end && until(*i) > part.start).map(|(_, (_, by))| by)
    }

    /// The title the last of the first `n` was made under.
    fn title_of(&self, n: usize) -> &str {
        self.titles.iter().rev().find(|(from, _)| *from < n).map_or("", |(_, title)| title)
    }

    /// The one person who made every one of them, where one did: they are no news to them.
    fn sole(&self) -> Option<&str> {
        let one = self.by.first()?.1.person.as_deref()?;
        self.by.iter().all(|(_, by)| by.person.as_deref() == Some(one)).then_some(one)
    }

    /// Who made all of those in `part`, an agent or a person, where one did: said to have made
    /// them only then.
    fn alone(&self, part: Range<usize>) -> Option<String> {
        let mut by = self.by_in(part);
        let one = by.next()?;
        by.all(|by| by.is(one)).then(|| said_by(one))
    }

    /// The first `seen` of them, and as many right after those as `person` made themselves:
    /// how far a person who saw `seen` of them has nothing new.
    fn seen_with_own(&self, seen: usize, person: &str) -> usize {
        let ends = self.by.iter().skip(1).map(|(from, _)| *from).chain(std::iter::once(self.at.len()));
        let mut to = seen;
        for ((_, by), end) in self.by.iter().zip(ends).filter(|(_, end)| *end > seen) {
            if by.person.as_deref() != Some(person) {
                break;
            }
            to = end;
        }
        to
    }

    /// How many there were before the first that anyone but `person` made, of those after the
    /// first `n`.
    fn others_from(&self, n: usize, person: &str) -> Option<usize> {
        Some(self.seen_with_own(n, person)).filter(|to| *to < self.len())
    }

    /// Where those a person made next after the first `n` end, where a person made the next
    /// and someone else one after.
    fn own_from(&self, n: usize) -> Option<usize> {
        let (_, next) = self.by.iter().rev().find(|(from, _)| *from <= n)?;
        self.others_from(n, next.person.as_deref()?)
    }

    /// How many of the last of those in `part` `person` made, in a row.
    fn own_last(&self, part: Range<usize>, person: &str) -> usize {
        let theirs = self.by.iter().rev().filter(|(from, _)| *from < part.end).take_while(|(_, by)| by.person.as_deref() == Some(person)).last();
        theirs.map_or(0, |(from, _)| part.end - (*from).max(part.start))
    }
}

/// A person's marks on a pin's counted changes: how many of them, from the first, they had
/// seen as they marked the row seen (0: they marked it unseen), and how many they archived.
/// Those that come after are new, and bring the row back, as a change does once it is written.
/// Whether they keep the row unread, where its event doesn't say so: those couldn't be written
/// ([`ArmadaEngine::write_marked`]). And how many they had looked at on a row they keep unread,
/// by its event or by this: the pin's dot goes for these, and the row stays new.
#[derive(Clone, Debug, Default)]
struct Mark {
    seen: Option<usize>,
    archived: usize,
    unread: bool,
    looked: usize,
}

/// Each person's [`Mark`], by person.
type Marks = HashMap<String, Mark>;

/// Who did something Activity lists (changed a pin, asked for a decision): an agent (its
/// handle and id) or a person (their name: what they did comes to them seen; and how the
/// host knew them, kept with it).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Actor {
    pub handle: Option<String>,
    pub agent_id: Option<String>,
    pub person: Option<String>,
    pub known: Option<KnownBy>,
}

impl Actor {
    /// Whether this is `other` too: the same agent, or the same person.
    fn is(&self, other: &Actor) -> bool {
        (&self.handle, &self.person) == (&other.handle, &other.person)
    }

    /// An inbox entry of theirs: it says who wrote it, by the agent's id or the person's name.
    pub(crate) fn entry(&self) -> crate::db::EntryOf {
        crate::db::EntryOf { writer: self.agent_id.clone(), person: self.person.clone(), ..Default::default() }
    }

    /// `payload` (an object) with who did it, where a person did: their name and how the
    /// host knew them (`by_person`, `by_known`). Nothing where an agent did.
    pub(crate) fn said_in(&self, mut payload: serde_json::Value) -> serde_json::Value {
        if let (Some(person), Some(map)) = (self.person.as_ref(), payload.as_object_mut()) {
            map.insert("by_person".into(), person.clone().into());
            if let Some(known) = self.known.and_then(|k| serde_json::to_value(k).ok()) {
                map.insert("by_known".into(), known);
            }
        }
        payload
    }
}

/// The turn, had alone till it is dropped ([`PinChanges::turn`]).
struct Turn<'a> {
    changes: &'a PinChanges,
    _turn: RwLockWriteGuard<'a, ()>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.changes.alone.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A person's marks in their turn, till it is dropped ([`PinChanges::marks_turn`]).
struct MarksTurn<'a> {
    changes: &'a PinChanges,
    tree: &'a str,
    person: &'a str,
    /// Theirs in [`Waiting::marking`].
    n: u64,
    turn: Turn<'a>,
}

impl MarksTurn<'_> {
    /// The events they are put on: those asked for, and what was counted on one of them as
    /// the marks came and has been written since ([`ArmadaEngine::write_pin`]); and, by
    /// pin, the first event of what came after the marks.
    fn on(&self) -> (BTreeSet<u64>, HashMap<String, u64>) {
        self.changes.pending.lock().unwrap_or_else(|e| e.into_inner()).marking.get(&self.n).map_or_else(Default::default, |m| (m.seqs.clone(), m.past.clone()))
    }

    /// They are put on event `seq` too.
    fn also_on(&self, seq: u64) {
        if let Some(m) = self.changes.pending.lock().unwrap_or_else(|e| e.into_inner()).marking.get_mut(&self.n) {
            m.seqs.insert(seq);
        }
    }
}

impl Drop for MarksTurn<'_> {
    fn drop(&mut self) {
        self.changes.pending.lock().unwrap_or_else(|e| e.into_inner()).marking.remove(&self.n);
        self.changes.marked.notify_all();
    }
}

impl PinChanges {
    /// How many wait for their turn.
    #[cfg(test)]
    fn waiting(&self) -> usize {
        self.waits.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `wait` done, said to be waiting while it is.
    fn waited<T>(&self, wait: impl FnOnce() -> T) -> T {
        #[cfg(test)]
        self.waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let had = wait();
        #[cfg(test)]
        self.waits.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        had
    }

    /// The turn, had alone.
    fn turn(&self) -> Turn<'_> {
        let turn = self.waited(|| self.turn.write().unwrap_or_else(|e| e.into_inner()));
        self.alone.store(true, std::sync::atomic::Ordering::SeqCst);
        Turn { changes: self, _turn: turn }
    }

    /// A list's turn, had by any number at once.
    fn list_turn(&self) -> RwLockReadGuard<'_, ()> {
        self.waited(|| self.turn.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// The turn of `person`'s marks asked for on events `seqs` of `tree`, once those that came
    /// before have had theirs: of two that undo each other, the later stands. Of what is counted
    /// they are on what they say the person had been shown (`counted_to`); where they don't say,
    /// on what is counted as they come, but for what no list can have had yet, and on nothing
    /// counted after.
    fn marks_turn<'a>(&'a self, tree: &'a str, person: &'a str, seqs: Vec<u64>, counted_to: Option<&[PinCounted]>) -> MarksTurn<'a> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.marks += 1;
        let n = pending.marks;
        let seqs: BTreeSet<u64> = seqs.into_iter().collect();
        let unlisted = |p: &Pending| {
            let counts = p.on_item()?;
            // Retention can move the pending changes to an older row. A
            // mark on the retired row stops at what was shown there.
            let listed = if p.last_seq.is_some_and(|on| seqs.contains(&on)) {
                counts.listed()
            } else {
                p.were_on.iter().filter(|on| seqs.contains(on)).map(|on| counts.on.get(on).copied().unwrap_or(0)).max().unwrap_or_else(|| counts.listed())
            };
            counts.made.others_from(listed, person)
        };
        let since = pending.counted.iter().filter(|((t, _), _)| t == tree).filter_map(|((_, name), p)| Some((name.clone(), unlisted(p)?))).collect();
        let counted_to = counted_to.map(|all| all.iter().map(|c| (c.name.clone(), c.to)).collect());
        pending.marking.insert(n, Marking { tree: tree.to_owned(), person: person.to_owned(), seqs, counted_to, since, past: HashMap::new() });
        #[cfg(test)]
        {
            drop(pending);
            let came = self.came.lock().unwrap().take();
            if let Some(f) = came {
                f();
            }
            pending = self.pending.lock().unwrap();
        }
        let first = |pending: &Waiting| pending.marking.first_key_value().is_none_or(|(k, _)| *k == n);
        if !first(&pending) {
            pending = self.waited(|| self.marked.wait_while(pending, |p| !first(p)).unwrap_or_else(|e| e.into_inner()));
        }
        drop(pending);
        let turn = MarksTurn { changes: self, tree, person, n, turn: self.turn() };
        #[cfg(test)]
        {
            let turned = self.turned.lock().unwrap().take();
            if let Some(f) = turned {
                f();
            }
        }
        turn
    }

    /// This run of the daemon counted, where it wasn't yet, in `turn`: it gives no number till it
    /// is ([`Numbers`]).
    fn ready(&self, _turn: &Turn<'_>, db: &crate::db::Db) -> Result<(), crate::db::DbError> {
        if !self.pending.lock().unwrap_or_else(|e| e.into_inner()).numbers.ready() {
            let last = db.count_meta(PIN_NUMBER_RUNS)? * A_RUN;
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).numbers.last = last;
        }
        Ok(())
    }

    /// The writer's own ([`ArmadaEngine::ensure_pin_writer`]): each pin's counted changes
    /// written once [`PIN_CHANGES_EVERY`] has passed since its last, and each tree's held
    /// push made once [`PINS_PUSHED_EVERY`] has, until nothing waits or the engine is gone.
    fn write_when_due(&self, engine: &std::sync::Weak<ArmadaEngine>) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            // (A pin written a minute ago and not changed since is forgotten; a tree pushed a
            // second ago with nothing held, too.)
            pending.counted.retain(|_, p| p.waits() || p.counts_on(now));
            pending.pushed.retain(|_, p| p.held || now.duration_since(p.at) < PINS_PUSHED_EVERY);
            let mut expired = HashSet::new();
            pending.updating.retain(|(tree, _), update| {
                if update.until <= now {
                    expired.insert(tree.clone());
                    return false;
                }
                true
            });
            for tree in expired {
                pending.queue_pins(&tree);
            }
            let writes = pending.counted.values().filter(|p| p.waits()).map(|p| p.written + PIN_CHANGES_EVERY);
            let pushes = pending.pushed.values().filter(|p| p.held).map(Pushed::due).chain(pending.untold.values().map(|owed| owed.due));
            let next = writes.chain(pending.updating.values().map(|u| u.until)).chain(pushes).chain(pending.receipts.iter().map(|(due, _)| *due)).min();
            let Some(at) = next.filter(|_| engine.strong_count() > 0) else {
                // (Said gone under the lock: a pin counted after it starts a writer again.)
                self.writer.store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            };
            if at > now {
                pending = match self.woken.wait_timeout(pending, at - now) {
                    Ok((guard, _)) => guard,
                    Err(e) => e.into_inner().0,
                };
                continue;
            }
            let pushes: Vec<String> = pending.pushed.iter().filter(|(_, p)| p.held && now >= p.due()).map(|(tree, _)| tree.clone()).collect();
            let untold: Vec<Untold> = pending.untold.iter().filter(|(_, owed)| owed.due <= now).map(|(what, _)| what.clone()).collect();
            drop(pending);
            if let Some(engine) = engine.upgrade() {
                engine.retry_receipts(Some(now));
                // (Each by itself: one that can't be read keeps no other waiting. And before the
                // rest, which waits for a pin that is being written.)
                for what in untold {
                    engine.tell_owed(&what, PIN_CHANGES_EVERY, Some(now));
                }
                engine.write_due_pin_changes(now);
                for tree in pushes {
                    engine.push_held(&tree);
                }
            }
            pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl ArmadaEngine {
    /// What waits to be written of each pin whose minute has passed by `now`, written: each in a
    /// turn of its own, so no list waits for more than one.
    fn write_due_pin_changes(&self, now: Instant) {
        let due: Vec<(String, String)> = {
            let pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.counted.iter().filter(|(_, p)| p.waits() && !p.counts_on(now)).map(|(key, _)| key.clone()).collect()
        };
        due.iter().for_each(|key| self.write_due(key, now));
    }

    /// What waits of pin `key`, written, if its time has come still by `now`.
    fn write_due(&self, key: &(String, String), now: Instant) {
        let turn = self.pin_changes.turn();
        if self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).counted.get(key).is_some_and(|p| !p.counts_on(now)) {
            // (Said in the daemon's log where it can't be: it waits.)
            let _ = self.write_pin(&turn, key);
        }
    }

    /// All that waits of pin `key` written, in its order, and each app told: all of it or none,
    /// so what was done after something is never told without it. Where it can't be, it waits as
    /// it was, for the next minute or the next request of the pin. Once it is written then, or
    /// numbered, the pins are told again, for the number it has only now. A change after what
    /// isn't one is the first of another run, told at once.
    ///
    /// What comes meanwhile stays with it: a change is counted after what is being written, and a
    /// mark that waits for its `turn`, on the event the changes were counted on, is on those
    /// counted before it came too, for that is where the person saw them.
    fn write_pin(&self, turn: &Turn<'_>, key: &(String, String)) -> Result<(), crate::db::DbError> {
        let lock = || self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !lock().counted.get(key).is_some_and(Pending::waits) {
            return Ok(());
        }
        let ready = self.pin_changes.ready(turn, &self.db);
        // (How many of those on its item each of their events goes to, and of `counts` all do;
        // and the rows those events say a person was given them on.)
        let (late, numbered, ends, n, was_on);
        let events = {
            let mut pending = lock();
            let Waiting { counted, marking, numbers, .. } = &mut *pending;
            let Some(p) = counted.get_mut(key) else { return Ok(()) };
            p.written = Instant::now();
            let had = p.counts.to;
            let events = ready.map(|()| {
                p.numbered(numbers);
                let marks = p.on_item().map_or_else(Vec::new, |counts| marking.values().filter(|m| m.tree == key.0).map(|m| m.on(&key.1, counts)).collect());
                p.events(&key.1, marks)
            });
            (late, numbered, n) = (p.failed, p.counts.to != had, p.counts.made.len());
            was_on = p.on_item().map(|counts| counts.on.clone()).unwrap_or_default();
            let (events, to) = events.map_or_else(|e| (Err(e), Vec::new()), |(events, ends)| (Ok(events), ends));
            ends = to;
            events
        };
        #[cfg(test)]
        {
            let taken = self.pin_changes.taken.lock().unwrap().take();
            if let Some(f) = taken {
                f(&key.1);
            }
        }
        let written = events.and_then(|events| self.db.append_pin_events(&key.0, &key.1, events));
        let row = if written.is_err() { self.row_of(key).ok().flatten() } else { None };
        let mut pending = lock();
        match &written {
            Ok(events) => {
                let rows: Vec<(usize, u64)> = ends.iter().copied().zip(events.iter().map(|ev| ev.seq)).collect();
                pending.on_events(key, &rows, &was_on);
                let last = events.last().filter(|ev| ev.kind == EventKind::PinChanged).map(|ev| ev.seq);
                if let Some(p) = pending.counted.get_mut(key) {
                    (p.failed, p.last_seq) = (false, last);
                    p.were_on.clear();
                    p.owed.clear();
                    p.counts.written(n);
                    if last.is_none() && !p.waits() {
                        pending.counted.remove(key);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("what was done of pin `{}` of project `{}` isn't written yet: {e}", key.1, key.0);
                if let Some(p) = pending.counted.get_mut(key) {
                    p.failed = true;
                    // (On the row as it is now: an older one, where retention took the one they
                    // were on; and on none known where the host can't read it, so the next list
                    // has them on the newest there is. A mark on the row they were on is on them
                    // still. Whoever has the row archived has it back for these.)
                    if p.last_seq != row {
                        p.were_on.extend(p.last_seq.take());
                        row.into_iter().for_each(|row| p.be_on(row));
                    }
                    p.archived = Some(HashSet::new());
                }
            }
        }
        // (Refused again with no number given, nothing is other than was told: the push that may be
        // owed keeps its time.)
        let told = late && (numbered || written.is_ok());
        if told {
            pending.queue_pins(&key.0);
        }
        drop(pending);
        if told || written.is_err() {
            self.ensure_pin_writer();
        }
        if written.is_err() && !late {
            // (On the pin's row from here on, not on one of their own.)
            self.broadcast(ServerPush::PinNews { tree_id: key.0.clone(), name: key.1.clone() });
        }
        for ev in written? {
            self.broadcast(ServerPush::Event(ev));
        }
        self.say_shown();
        self.archived_now(turn, key);
        Ok(())
    }

    /// The changes a person was given on another event's row than their own ([`Waiting::shown`])
    /// said so in their events: a reference to that row shows them too, by any daemon from here
    /// on. Each that the host can't write is kept, and tried again with the next, and as the
    /// daemon hands itself over.
    fn say_shown(&self) {
        let lock = || self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let shown: Vec<(u64, u64)> = lock().shown.iter().copied().collect();
        if shown.is_empty() {
            return;
        }
        let kept = |e: &crate::db::DbError| tracing::warn!("what a reference to a pin's row is to show wasn't written, and is kept to be written again: {e}");
        match self.db.pin_changes_were_on(&shown) {
            Ok(refused) => {
                let mut pending = lock();
                shown.iter().filter(|pair| !refused.contains_key(pair)).for_each(|pair| _ = pending.shown.remove(pair));
                drop(pending);
                refused.values().for_each(kept);
            }
            Err(e) => kept(&e),
        }
    }

    /// Who has pin `key`'s row archived now that its newest event was written, or a person
    /// archived it or brought it back. What someone else changed as that was done is written
    /// at once, as it would be from here on: counted, it would stay among what is archived.
    /// (So is any, where the host can't read who has: the next asks again.)
    fn archived_now(&self, turn: &Turn<'_>, key: &(String, String)) {
        let lock = || self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(on) = lock().counted.get(key).filter(|p| !p.failed).and_then(|p| p.last_seq) else { return };
        let archived = self.db.archived_by(on).inspect_err(|e| tracing::warn!("who has a pin's row archived couldn't be read: {e}")).ok();
        let mut pending = lock();
        let Some(p) = pending.counted.get_mut(key) else { return };
        let by = p.counts.made.sole();
        let others = archived.as_ref().is_none_or(|who| who.iter().any(|who| by != Some(who.as_str())));
        p.archived = archived;
        drop(pending);
        if others {
            let _ = self.write_pin(turn, key);
        }
    }

    /// The event pin `pin`'s row is on, where it has one that says its changes: its newest is
    /// one.
    fn row_of(&self, (tree, name): &(String, String)) -> Result<Option<u64>, crate::db::DbError> {
        Ok(self.db.pin_run(tree, "\u{0}", name)?.map(|run| run.head.seq))
    }

    /// `take` takes the events of `tree` that its retention says go, and says whether any did, in a
    /// turn had alone: each mark and each list has them all, or what is left. Where the event a
    /// pin's changes are counted on goes, none is counted on it from here on, and what was is on
    /// no list: written now, it is.
    pub(crate) fn retention_takes(&self, tree: &str, take: &mut dyn FnMut() -> bool) {
        let turn = self.pin_changes.turn();
        if !take() {
            return;
        }
        let lock = || self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let pins: Vec<_> = lock().counted.iter().filter(|((t, _), _)| t == tree).map(|(pin, p)| (pin.clone(), p.last_seq)).collect();
        for (pin, on) in &pins {
            let row = self.row_of(pin).ok().flatten();
            if row.is_none() || row != *on {
                let _ = self.write_pin(&turn, pin);
                lock().counted.retain(|key, p| key != pin || p.waits());
            }
        }
    }

    /// Whether more can be done of pin `name` of `tree`, asked under `pin_writes` before the pin
    /// is saved: where what was done of it before couldn't be written, that is tried again now,
    /// and nothing more is done of the pin till it is. So what waits is never more than a
    /// minute's changes and one request's, and none of them is ever taken for a change of the
    /// next pin made by its name.
    pub(super) fn pin_writable(&self, tree: &str, name: &str) -> Result<(), (String, String)> {
        let key = (tree.to_owned(), name.to_owned());
        let failed = || self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).counted.get(&key).is_some_and(|p| p.failed);
        // (With no turn where nothing failed: a change waits for no other pin's to be written.)
        if !failed() {
            return Ok(());
        }
        let turn = self.pin_changes.turn();
        if failed() { self.write_pin(&turn, &key).map_err(|e| e.refusal()) } else { Ok(()) }
    }

    pub(super) fn report_pin_update(&self, pin: &PinInfo, report: PinUpdate) {
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let update = Updating { owner: pin.owner.clone(), report, until: Instant::now() + Duration::from_secs(300) };
        pending.updating.insert((pin.tree_id.clone(), pin.name.clone()), update);
        pending.queue_pins(&pin.tree_id);
        drop(pending);
        self.ensure_pin_writer();
    }

    pub(super) fn clear_pin_update(&self, tree: &str, name: &str) {
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.updating.remove(&(tree.to_owned(), name.to_owned())).is_some() {
            pending.queue_pins(tree);
            drop(pending);
            self.ensure_pin_writer();
        }
    }

    pub(super) fn end_pin_updates(&self, tree: &str, handle: &str) {
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let before = pending.updating.len();
        pending.updating.retain(|(t, _), u| t != tree || (u.owner != handle && u.report.by != handle));
        if before != pending.updating.len() {
            pending.queue_pins(tree);
            drop(pending);
            self.ensure_pin_writer();
        }
    }

    pub(super) fn check_pin_ready(&self, tree: &str, name: &str) -> Result<(), (String, String)> {
        let pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.updating.get(&(tree.to_owned(), name.to_owned())).is_some_and(|u| u.until > Instant::now()) {
            return Err(("pin_updating".into(), format!("The pin “{name}” is updating. Check it again before sending your answer.")));
        }
        Ok(())
    }

    fn pin_snapshot(&self, pins: Vec<PinInfo>) -> Vec<PinInfo> {
        let mut pins = self.sources_as_they_are(pins);
        self.show_pin_updates(&mut pins);
        pins
    }

    /// The pins of `tree` as they are kept, each with how far its changes go: what every answer
    /// and push of them is made from. The numbers are read first. A change made between the two
    /// reads is then in what a pin says and not in its number, and a mark that gives the number
    /// never takes for seen what nobody was shown.
    pub(crate) fn counted_pins(&self, tree: &str) -> Result<Vec<PinInfo>, crate::db::DbError> {
        let numbers = self.pin_numbers(tree, self.db.pin_names(tree)?.into_iter().collect())?;
        #[cfg(test)]
        self.pin_changes.numbers_hold.here(&(tree.to_owned(), String::new()));
        let mut pins = self.db.list_pins(tree)?;
        for pin in &mut pins {
            pin.counted_to = Some(numbers.get(&pin.name).copied().unwrap_or(0));
        }
        Ok(pins)
    }

    /// How far the changes of pins `names` of `tree` go ([`PinCounted`]): as counted, else as
    /// each one's newest event says, 0 where none does.
    fn pin_numbers(&self, tree: &str, names: Vec<String>) -> Result<HashMap<String, u64>, crate::db::DbError> {
        // (What is counted first: written meanwhile, its event says the same.)
        let counted: Vec<(String, u64)> = {
            let pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.counted.iter().filter(|((t, _), _)| t == tree).filter_map(|((_, name), p)| Some((name.clone(), p.counts.to?))).collect()
        };
        let mut numbers = self.db.pin_numbers(tree, &names)?;
        for (name, to) in counted {
            if let Some(number) = numbers.get_mut(&name) {
                *number = to.max(*number);
            }
        }
        Ok(numbers)
    }

    pub(super) fn show_pin_updates(&self, pins: &mut [PinInfo]) {
        let pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.updating.is_empty() {
            return;
        }
        let now = Instant::now();
        for pin in pins {
            pin.updating = pending.updating.get(&(pin.tree_id.clone(), pin.name.clone())).filter(|u| u.owner == pin.owner && u.until > now).map(|u| u.report.clone());
        }
    }

    /// The person a request of `caller`'s is from, for their marks and as what they do is
    /// said to be theirs: the one a bridge connecting a person from elsewhere stamped on it
    /// (from the key it took them by, whatever the app said); on this computer, the handle
    /// its app gives, else the account (`oa` in a shell, an app with no handle). A person
    /// known by a key and an app of this computer by the same handle are one person, with
    /// one set of marks: each record says how the host knew them ([`Self::known_of`]).
    /// The first time an app of this computer is used by a handle that isn't the account's,
    /// the account's marks are carried over to it, once ([`crate::db::Db::carry_marks`]).
    /// Only ever of a person's request: an agent's has no user (`handle` drops it).
    pub(crate) fn person_of(&self, caller: &CallerContext) -> String {
        self.person_with_marks(caller).unwrap_or_else(|e| {
            tracing::warn!("the account's Activity marks weren't carried over to a person of this computer: {e}");
            caller.user.as_ref().map_or(&*self.user_name, |user| user.handle.trim()).to_owned()
        })
    }

    fn person_with_marks(&self, caller: &CallerContext) -> Result<String, crate::db::DbError> {
        let Some(user) = caller.user.as_ref().filter(|u| !u.handle.trim().is_empty()) else { return Ok(self.user_name.clone()) };
        let handle = user.handle.trim();
        let carries = matches!(user.auth_level, AuthLevel::LocalPeer { .. }) && handle != self.user_name;
        if carries && !self.marks_carried.lock().unwrap_or_else(|e| e.into_inner()).contains(handle) {
            self.carry_marks_to(handle)?;
        }
        Ok(handle.to_owned())
    }

    /// The account's marks carried over to `handle` ([`Self::person_of`]), once: on what is
    /// written, and on what is counted.
    fn carry_marks_to(&self, handle: &str) -> Result<(), crate::db::DbError> {
        let turn = self.pin_changes.turn();
        let mut carried = self.marks_carried.lock().unwrap_or_else(|e| e.into_inner());
        if carried.contains(handle) {
            return Ok(());
        }
        let any = self.db.carry_marks(&self.user_name, handle)?;
        carried.insert(handle.to_owned());
        drop(carried);
        if !any {
            return Ok(());
        }
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        for counts in pending.counted.values_mut().filter_map(Pending::on_item_mut) {
            if let Some(mark) = counts.marked.get(&self.user_name).cloned() {
                counts.marked.entry(handle.to_owned()).or_insert(mark);
            }
        }
        let pins: Vec<(String, String)> = pending.counted.keys().cloned().collect();
        drop(pending);
        // (A row the account had archived is archived for them now: the account's own changes
        // counted on it, no news to the account, are to them.)
        pins.iter().for_each(|pin| self.archived_now(&turn, pin));
        Ok(())
    }

    /// How the host knew the person a request of `caller`'s is from ([`Self::person_of`]):
    /// as their connection says; this computer where it says no one.
    pub(crate) fn known_of(caller: &CallerContext) -> KnownBy {
        caller.user.as_ref().filter(|u| !u.handle.trim().is_empty()).map_or(KnownBy::ThisComputer, |u| KnownBy::from(&u.auth_level))
    }

    /// Who `caller` is, acting: its agent, else its person. (In a frame of its own: an
    /// agent's record is large, and `dispatch`'s frame holds every arm's.)
    #[inline(never)]
    pub(crate) fn acting(&self, caller: &CallerContext) -> Result<Actor, (String, String)> {
        let agent = self.resolve_caller_agent(caller)?;
        Ok(self.actor_of(caller, agent.as_ref()))
    }

    /// Who is acting: `agent` where an agent asks, else `caller`'s person.
    pub(crate) fn actor_of(&self, caller: &CallerContext, agent: Option<&crate::db::StoredAgent>) -> Actor {
        match agent {
            Some(agent) => Actor { handle: Some(agent.manifest.handle.clone()), agent_id: Some(agent.agent_id.clone()), person: None, known: None },
            None => Actor { person: Some(self.person_of(caller)), known: Some(Self::known_of(caller)), ..Actor::default() },
        }
    }

    /// An entry put under the Status Board's Decisions for Owner (`entry_id`, by `by`):
    /// asked of the person, an item of Activity until it leaves that section.
    pub(crate) fn decision_asked(&self, tree: &str, by: &Actor, entry_id: &str, text: &str) {
        let summary = format!("{} asks you to decide: {}", said_by(by), crate::engine::hooks::one_line(text, 200));
        let payload = by.said_in(serde_json::json!({ "entry_id": entry_id, "text": text }));
        let _ = self.emit(tree, by.agent_id.as_deref(), by.handle.as_deref(), EventKind::DecisionAsked, summary, payload, None);
    }

    /// Pin `name` of `tree` asks for the person (`EventKind::PinAsked`, by its owner or the
    /// tree's lead), or the person is told what it waits on (`waits`: its kind's data
    /// says): an item of Activity's Wants You while the ask stands (or what it told of
    /// still waits), answered by the person who presses the pin or says Got It (a
    /// `PersonActed` about `pin-ask:ASK_ID`). Each app says it as it says what arrives.
    pub(crate) fn pin_asked(&self, tree: &str, by: &Actor, name: &str, title: &str, ask: &PinAsk) {
        #[cfg(test)]
        self.pin_changes.record_hold.here(&(tree.to_owned(), "pin attention".into()));
        let summary = pin_ask_line(&said_by(by), title, &ask.why, ask.waits);
        let mut payload = serde_json::json!({ "name": name, "title": title, "why": ask.why, "ask_id": ask.ask_id });
        if let Some(on) = ask.waits {
            payload["waits"] = serde_json::to_value(on).unwrap_or_default();
        }
        let _ = self.emit(tree, by.agent_id.as_deref(), by.handle.as_deref(), EventKind::PinAsked, summary, by.said_in(payload), None);
    }

    /// Pin `name` of `tree` made (`EventKind::PinAdded`), told at once.
    pub(crate) fn pin_made(&self, tree: &str, name: &str, title: &str, by: &Actor) {
        self.pin_told(tree, name, title, EventKind::PinAdded, by);
    }

    /// Pin `name` of `tree` removed (`EventKind::PinRemoved`), told at once, after what was
    /// counted of its changes.
    pub(crate) fn pin_removed(&self, tree: &str, name: &str, title: &str, by: &Actor) {
        self.pin_told(tree, name, title, EventKind::PinRemoved, by);
    }

    fn pin_told(&self, tree: &str, name: &str, title: &str, kind: EventKind, by: &Actor) {
        let did = if kind == EventKind::PinAdded { "pinned" } else { "removed the pin" };
        let summary = format!("{} {did} “{title}”", said_by(by));
        self.pin_event(tree, name, kind, summary, serde_json::json!({ "name": name, "title": title }), by);
    }

    /// What was done to pin `name` of `tree` other than a change of what it shows (`kind`: made,
    /// removed, its source set or taken off), told at once. It ends a run of its changes: those
    /// counted are written before it, and the next is the first of another, so a mark on the run
    /// goes no further. It says the pin's number ([`PinCounted`]), which for what is done of its
    /// source is the last one's: a mark sees it where it has seen the pin as it was then. Asked
    /// under the hold of `pin_writes` it was done under, so that it is told in its order.
    pub(super) fn pin_event(&self, tree: &str, name: &str, kind: EventKind, summary: String, payload: serde_json::Value, by: &Actor) {
        let key = (tree.to_owned(), name.to_owned());
        #[cfg(test)]
        self.pin_changes.record_hold.here(&key);
        let turn = self.pin_changes.turn();
        {
            let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            let p = pending.counted.entry(key.clone()).or_insert_with(|| Pending::new(Counts::default()));
            if !p.counts.made.is_empty() {
                let rest = Counts { to: p.counts.to, ..Counts::default() };
                p.owed.push(Owed::Changes(std::mem::replace(&mut p.counts, rest)));
            }
            p.owed.push(Owed::Done(Done { kind, by: by.clone(), summary, payload, to: None }));
        }
        let _ = self.write_pin(&turn, &key);
    }

    /// Pin `name` of `tree` changed: told at once where none was told of it in the last
    /// [`PIN_CHANGES_EVERY`], else counted, and written as one event when that has passed
    /// (or as the daemon is updated: [`Self::write_counted_pin_changes`]). Asked as
    /// [`Self::pin_event`] is.
    pub(crate) fn pin_changed(&self, tree: &str, name: &str, title: &str, by: Actor) {
        let key = (tree.to_owned(), name.to_owned());
        #[cfg(test)]
        {
            self.pin_changes.record_hold.here(&key);
            let changed = self.pin_changes.changed.lock().unwrap().take();
            if let Some(f) = changed {
                f();
            }
        }
        let lock = || self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        // (One of a minute's is counted with no turn, whatever is being written. Told at once, it
        // has its turn first, and may be one to count by then; so it does where nothing has a
        // number yet, or other than changes waits.)
        let counts = |pending: &Waiting| pending.numbers.ready() && pending.counted.get(&key).is_some_and(|p| p.owed.is_empty() && p.counts_of(Instant::now(), &by));
        let mut pending = lock();
        let mut turn = None;
        if !counts(&pending) {
            drop(pending);
            let alone = self.pin_changes.turn();
            // (What waits past its minute, the writer not yet there, or not started: written
            // first, this change the first counted after it.)
            if lock().counted.get(&key).is_some_and(|p| p.waits() && !p.counts_on(Instant::now())) {
                let _ = self.write_pin(&alone, &key);
            }
            let _ = self.pin_changes.ready(&alone, &self.db);
            pending = lock();
            turn = Some(alone);
        }
        let on_item = pending.counted.get(&key).and_then(Pending::on_item).map_or(0, |counts| counts.made.len());
        pending.comes(&key, &by, on_item);
        let Waiting { counted, numbers, .. } = &mut *pending;
        // (On a row someone else archived it is told at once too, and brings the row back.)
        let at_once = turn.as_ref().filter(|_| !counted.get(&key).is_some_and(|p| p.counts_of(Instant::now(), &by)));
        let p = counted.entry(key.clone()).or_insert_with(|| Pending::new(Counts::default()));
        let first = p.counts.made.is_empty();
        // (A list is read in no turn had alone: the next has this one, and none has yet.)
        let news = p.counts.add(title, by, !self.pin_changes.alone.load(std::sync::atomic::Ordering::SeqCst));
        p.counts.to = p.counts.to.map(|to| numbers.after(to));
        // (The first since what couldn't be written: said with its number, not the one the
        // pin had before.)
        if numbers.ready() && p.counts.to.is_none() {
            p.numbered(numbers);
        }
        drop(pending);
        if let Some(turn) = at_once {
            let _ = self.write_pin(turn, &key);
            return;
        }
        drop(turn);
        // (Newly counted: a time for the writer to be told of. The rest wake nothing.)
        if first {
            self.ensure_pin_writer();
        }
        if news {
            self.broadcast(ServerPush::PinNews { tree_id: tree.to_owned(), name: name.to_owned() });
        }
    }

    /// Every pin's changes counted and not yet written, written now: as the daemon hands
    /// itself over to its next build (none is held across). A daemon stopped otherwise
    /// writes none: those changes' count is lost, the pins themselves kept.
    pub fn write_counted_pin_changes(&self) {
        self.retry_receipts(None);
        let turn = self.pin_changes.turn();
        let pins: Vec<(String, String)> = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).counted.keys().cloned().collect();
        for pin in &pins {
            let _ = self.write_pin(&turn, pin);
        }
        self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).counted.retain(|_, p| p.waits());
        self.say_shown();
        self.pin_changes.woken.notify_all();
    }

    /// Tree `tree`'s pins changed: read as they are now, and pushed to the apps at once where
    /// none were in the last [`PINS_PUSHED_EVERY`], else held, and the newest pushed at its end.
    /// (Held as the daemon is updated, none is: the apps read every pin as they connect again.)
    /// Where they can't be read, no app is told of any (one told of none would show an empty
    /// board), and they are pushed once they can be.
    pub(crate) fn pins_told(&self, tree: &str) -> Result<Vec<PinInfo>, crate::db::DbError> {
        #[cfg(test)]
        self.pin_changes.push_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _telling = self.pin_changes.telling.lock().unwrap_or_else(|e| e.into_inner());
        // (Before they are read: a push asked for since is for what these may not say, and stays
        // asked for.)
        let held = {
            let now = Instant::now();
            let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            match pending.pushed.get_mut(tree).filter(|p| now.duration_since(p.at) < PINS_PUSHED_EVERY) {
                Some(p) => {
                    let first = !p.held || p.unread;
                    (p.held, p.unread) = (true, false);
                    drop(pending);
                    if first {
                        self.ensure_pin_writer();
                    }
                    true
                }
                None => {
                    pending.pushed.insert(tree.to_owned(), Pushed { at: now, held: false, unread: false });
                    false
                }
            }
        };
        let pins = self.counted_pins(tree);
        #[cfg(test)]
        self.pin_changes.numbers_hold.here(&(tree.to_owned(), "told".into()));
        match &pins {
            Err(e) => self.told_later(tree, e),
            Ok(pins) if held => self.wanting_told(tree, pins),
            Ok(pins) => {
                if let Err(e) = self.push_pins(tree, pins) {
                    self.told_later(tree, &e);
                }
            }
        }
        pins
    }

    /// What is to be told of `tree`'s pins couldn't be read: the pin writer reads it again.
    fn told_later(&self, tree: &str, e: &crate::db::DbError) {
        tracing::warn!("the pins of project `{tree}` changed, and can't be read to tell its apps yet: {e}");
        self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).queue_pins(tree);
        self.ensure_pin_writer();
    }

    /// `what` changed: read and told by `tell`, which answers the number it was read under. Where
    /// it can't be read, the pin writer reads it after `again`.
    pub(super) fn read_and_told<T>(&self, what: &Untold, again: Duration, tell: impl FnOnce() -> Result<(u64, T), crate::db::DbError>) -> Result<(u64, T), crate::db::DbError> {
        let began = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).begun(&self.db, Some(what));
        self.read_and_told_as(began, what, again, tell)
    }

    /// [`Self::read_and_told`], begun as number `began`.
    fn read_and_told_as<T>(&self, began: u64, what: &Untold, again: Duration, tell: impl FnOnce() -> Result<(u64, T), crate::db::DbError>) -> Result<(u64, T), crate::db::DbError> {
        let told = tell();
        #[cfg(test)]
        if told.is_err() {
            self.pin_changes.numbers_hold.here(&(what.to_string(), "failed".into()));
        }
        let owed = {
            let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            match &told {
                Ok((said, _)) => pending.was_told(what, *said),
                Err(_) => pending.not_read(what, began, again),
            }
            pending.ended(began);
            pending.untold.contains_key(what)
        };
        if owed {
            if let Err(e) = &told {
                tracing::warn!("{what} changed, and can't be read to tell the apps yet: {e}");
            }
            self.ensure_pin_writer();
        }
        told
    }

    /// `what` read and told, where it is still owed and nobody is reading it (`due_by`: and its
    /// time has come); where it can't be read, by the pin writer after `again`.
    fn tell_owed(&self, what: &Untold, again: Duration, due_by: Option<Instant>) {
        #[cfg(test)]
        self.pin_changes.numbers_hold.here(&(what.to_string(), "owed".into()));
        let began = {
            let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.may_be_read(what, due_by) {
                return;
            }
            pending.begun(&self.db, Some(what))
        };
        let _ = match what {
            Untold::Thread(tree, name) => self.read_and_told_as(began, what, again, || self.push_thread(tree, name)).map(drop),
            Untold::Projects => self.read_and_told_as(began, what, again, || self.push_projects()).map(drop),
        };
    }

    /// Messages `ids` given to an agent of `tree`, kept as given: the threads of the pins' comments
    /// among them, whose receipts say delivered from then on. Each is owed as of that moment, so
    /// whatever tells one after it settles it, before this returns too.
    pub(super) fn confirmed_given(&self, tree: &str, ids: &[String]) -> Vec<Untold> {
        self.confirm_given_now(tree, ids).unwrap_or_else(|error| {
            tracing::warn!(%error, "the pin writer will retry the delivery confirmation for project {tree}");
            self.owe_receipt(Receipt::Given { tree: tree.to_owned(), ids: ids.to_vec() }, PINS_PUSHED_EVERY);
            Vec::new()
        })
    }

    fn confirm_given_now(&self, tree: &str, ids: &[String]) -> Result<Vec<Untold>, crate::db::DbError> {
        let began = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).begun(&self.db, None);
        #[cfg(test)]
        self.pin_changes.numbers_hold.here(&(tree.to_owned(), "giving".into()));
        let (as_of, pins) = self.db.confirm_given(ids).inspect_err(|_| {
            self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).ended(began);
        })?;
        #[cfg(test)]
        if !pins.is_empty() {
            self.pin_changes.numbers_hold.here(&(tree.to_owned(), "given".into()));
        }
        let threads: Vec<Untold> = pins.into_iter().map(|pin| Untold::Thread(tree.to_owned(), pin)).collect();
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        threads.iter().for_each(|thread| pending.owe(thread, as_of, Instant::now() + PINS_PUSHED_EVERY));
        pending.ended(began);
        Ok(threads)
    }

    pub(super) fn comment_refused(&self, tree: &str, pin: &str, comment: (u64, u64), to: &str, why: &str) {
        if let Err(error) = self.db.pin_comment_kept_from(comment, to, why) {
            tracing::warn!(%error, "the pin writer will retry the refusal receipt on {tree}/{pin}");
            self.owe_receipt(Receipt::Refused { tree: tree.into(), pin: pin.into(), comment, to: to.into(), why: why.into() }, PINS_PUSHED_EVERY);
        }
    }

    fn owe_receipt(&self, receipt: Receipt, after: Duration) {
        self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).receipts.push((Instant::now() + after, receipt));
        self.ensure_pin_writer();
    }

    fn retry_receipts(&self, due: Option<Instant>) {
        let waiting: Vec<_> = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).receipts.extract_if(.., |(at, _)| due.is_none_or(|now| *at <= now)).collect();
        for (_, receipt) in waiting {
            let written = match &receipt {
                Receipt::Given { tree, ids } => self.confirm_given_now(tree, ids).map(|threads| self.threads_owed_told(&threads)),
                Receipt::Refused { tree, pin, comment, to, why } => self.db.pin_comment_kept_from(*comment, to, why).map(|kept| {
                    if kept {
                        let _ = self.thread_told(tree, pin);
                    }
                }),
            };
            if written.is_err() {
                self.owe_receipt(receipt, PIN_CHANGES_EVERY);
            }
        }
    }

    /// Those of `threads` still owed ([`Self::confirmed_given`]) told as they are now, each looked
    /// at as its turn comes: another may have been told while the one before it was.
    pub(super) fn threads_owed_told(&self, threads: &[Untold]) {
        threads.iter().for_each(|thread| self.tell_owed(thread, PINS_PUSHED_EVERY, None));
    }

    /// The push of `tree`'s pins that was held for its second's end, made: the newest, read as
    /// they are pushed. None is made where one was at once since the writer woke for it.
    fn push_held(&self, tree: &str) {
        #[cfg(test)]
        self.pin_changes.numbers_hold.here(&(tree.to_owned(), "held".into()));
        let _writing = self.pin_writes.lock().unwrap_or_else(|e| e.into_inner());
        let _telling = self.pin_changes.telling.lock().unwrap_or_else(|e| e.into_inner());
        {
            let now = Instant::now();
            let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            let Some(p) = pending.pushed.get_mut(tree).filter(|p| p.held && now >= p.due()) else { return };
            *p = Pushed { at: now, held: false, unread: false };
        }
        if let Err(e) = self.counted_pins(tree).and_then(|pins| self.push_pins(tree, &pins)) {
            tracing::warn!("the pins of project `{tree}` can't be read, and its apps aren't told of them yet: {e}");
            let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = pending.pushed.get_mut(tree).filter(|p| !p.held) {
                (p.held, p.unread) = (true, true);
            }
        }
    }

    /// `tree`'s `pins`, and its bands, told to every app: each source's state as it is now laid
    /// over them, as `PinList` lays it. (Its lock is taken with none of these: nothing pushes
    /// holding it.) The second in which no other is made begins now, however long they took to
    /// read. `telling` is held.
    fn push_pins(&self, tree: &str, pins: &[PinInfo]) -> Result<(), crate::db::DbError> {
        let bands = self.db.pin_bands(tree)?;
        self.broadcast(ServerPush::PinsUpdated { tree_id: tree.to_owned(), pins: self.pin_snapshot(pins.to_vec()), bands });
        let at = Instant::now();
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.pushed.entry(tree.to_owned()).or_insert(Pushed { at, held: false, unread: false }).at = at;
        drop(pending);
        self.wanting_told(tree, pins);
        Ok(())
    }

    /// The projects told again where other than was last told of `tree`'s `pins` want the person.
    fn wanting_told(&self, tree: &str, pins: &[PinInfo]) {
        let changed = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).wanting_changed(tree, pins);
        if changed {
            let _ = self.projects_changed();
        }
    }

    /// The changes counted of each pin whose changes the marks in `turn` name, written: a
    /// person who archives, brings back, reads or keeps unread what a row says does it to
    /// events, which stay as they were marked whatever comes after. The pins, but those whose
    /// changes can't be written, or couldn't as they were last tried: the marks are kept with
    /// these ([`Self::counted_marked`]), which are tried again in their minute, and are on the row
    /// that shows them now.
    fn write_marked(&self, turn: &MarksTurn<'_>) -> Result<Vec<(String, String)>, crate::db::DbError> {
        let lock = || self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !lock().counted.keys().any(|(tree, _)| tree == turn.tree) {
            return Ok(Vec::new());
        }
        let seqs = turn.on().0;
        let mut pins: Vec<(String, String)> = self.db.pins_changed_in(turn.tree, &Vec::from_iter(seqs.iter().copied()))?.into_iter().map(|name| (turn.tree.to_owned(), name)).collect();
        // (Named by the event they are counted on too: retention may have taken that since.)
        let named: HashSet<&str> = pins.iter().map(|(_, name)| name.as_str()).collect();
        let counted: Vec<_> = lock().counted.iter().filter(|((tree, name), p)| tree == turn.tree && p.is_on(&seqs) && !named.contains(name.as_str())).map(|(pin, _)| pin.clone()).collect();
        pins.extend(counted);
        let failed: HashSet<(String, String)> = lock().counted.iter().filter(|((tree, _), p)| tree == turn.tree && p.failed).map(|(pin, _)| pin.clone()).collect();
        pins.retain(|pin| !failed.contains(pin) && self.write_pin(&turn.turn, pin).is_ok());
        self.on_rows_now(turn)?;
        Ok(pins)
    }

    /// The marks in `turn` put on the row, as it is now, of each pin with changes counted on an
    /// event they name: retention may have taken that event since, and the row they were made on
    /// had the older changes that are left too ([`crate::db::Db::purge_retention`] leaves none of
    /// an earlier pin's as its newest). Those pins, by name, and the row of each.
    fn on_rows_now(&self, turn: &MarksTurn<'_>) -> Result<Vec<(String, u64)>, crate::db::DbError> {
        let seqs = turn.on().0;
        let pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let named: Vec<_> = pending.counted.iter().filter(|((tree, _), p)| tree == turn.tree && p.on_item().is_some() && p.is_on(&seqs)).map(|(pin, p)| (pin.clone(), p.last_seq)).collect();
        drop(pending);
        let mut rows = Vec::new();
        for (pin, on) in named {
            let Some(on) = on.map_or_else(|| self.row_of(&pin), |on| Ok(Some(on)))? else { continue };
            turn.also_on(on);
            rows.push((pin.1, on));
        }
        Ok(rows)
    }

    /// The person whose turn it is looks at the rows they name: on each with changes counted, the
    /// look is on the row as it is now ([`Self::on_rows_now`]). The pins they keep unread by the
    /// event of that row, by name.
    fn looks_at(&self, turn: &MarksTurn<'_>) -> Result<HashSet<String>, crate::db::DbError> {
        let mut kept = HashSet::new();
        for (pin, on) in self.on_rows_now(turn)? {
            if self.db.activity_row(turn.tree, turn.person, on)?.is_some_and(|row| row.kept_unread) {
                kept.insert(pin);
            }
        }
        #[cfg(test)]
        {
            let looks = self.pin_changes.looks.lock().unwrap().take();
            if let Some(f) = looks {
                f();
            }
        }
        Ok(kept)
    }

    /// The marks in `turn` kept with what is counted on events `seqs`, till that is written: seen
    /// or not, archived or not and kept unread or not, where given, each up to where the marks came
    /// or the person had been shown ([`Marking::on`]). Seen and archived otherwise, what is counted
    /// is written first ([`Self::write_marked`]): these are a look's, and those on changes that
    /// couldn't be written. On a row they keep unread (`kept`, [`Self::looks_at`], or marked so
    /// here) a look reads nothing: it says how many they looked at.
    fn counted_marked(&self, turn: &MarksTurn<'_>, seqs: &BTreeSet<u64>, kept: &HashSet<String>, saved: Vec<u64>, (seen, archived, unread): (Option<bool>, Option<bool>, Option<bool>)) {
        let made_unseen = (seen == Some(false) && archived != Some(false)).then(|| saved.into_iter().collect::<HashSet<_>>());
        let mut news: Vec<String> = Vec::new();
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Waiting { counted, marking, .. } = &mut *pending;
        let Some(marks) = marking.get(&turn.n) else { return };
        for ((_, name), p) in counted.iter_mut().filter(|((tree, _), p)| tree == turn.tree && p.is_on(seqs)) {
            let saved_archive = p.last_seq.is_some_and(|seq| seqs.contains(&seq) && made_unseen.as_ref().is_some_and(|rows| !rows.contains(&seq)));
            let Some(item) = p.on_item_mut() else { continue };
            let (n, on) = (item.made.len(), marks.on(name, item));
            let m = item.marked.entry(turn.person.to_owned()).or_default();
            // Like a saved row, an archived change stays read until it is
            // brought back explicitly or someone else changes the pin.
            if saved_archive && item.made.seen_with_own(m.archived, turn.person) == n {
                continue;
            }
            if let Some(unread) = unread {
                (m.unread, m.looked) = (unread, 0);
            }
            match seen {
                Some(true) if unread.is_none() && (m.unread || kept.contains(name)) => m.looked = on.max(m.looked),
                // (None of them seen is no mark on them: at 0, the whole run is new.)
                Some(true) => m.seen = Some(on.max(m.seen.unwrap_or(0))).filter(|&seen| seen > 0),
                Some(false) => m.seen = Some(0),
                None => {}
            }
            match archived {
                Some(true) => m.archived = m.archived.max(on),
                Some(false) => m.archived = 0,
                None => {}
            }
            if (seen == Some(true) && m.seen.unwrap_or(0).max(m.looked) < n) || (archived == Some(true) && m.archived < n) {
                news.push(name.clone());
            }
        }
        drop(pending);
        // (Told again now that the marks are on: an app that listed the pin before that has
        // what came after them in one count with what they read.)
        for name in news {
            self.broadcast(ServerPush::PinNews { tree_id: turn.tree.to_owned(), name });
        }
    }

    /// The thread that writes counted changes and makes held pushes, started where none is
    /// (else told of something newly waiting): asleep until the earliest is due, woken by
    /// nothing else, gone when nothing waits. It holds what waits alone, and the engine
    /// only to write and push.
    fn ensure_pin_writer(&self) {
        use std::sync::atomic::Ordering;
        let changes = std::sync::Arc::clone(&self.pin_changes);
        if changes.writer.swap(true, Ordering::SeqCst) {
            changes.woken.notify_all();
            return;
        }
        let weak = self.self_weak.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let start = || {
            #[cfg(test)]
            if changes.fail_writer.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::other("thread unavailable"));
            }
            let work = std::sync::Arc::clone(&changes);
            std::thread::Builder::new().name("armada-pin-changes".into()).spawn(move || work.write_when_due(&weak))
        };
        if let Err(error) = start() {
            changes.writer.store(false, Ordering::SeqCst);
            tracing::warn!(%error, "the monitor will retry starting the pin writer");
            changes.retry_writer.store(true, Ordering::SeqCst);
            self.ptys.wake_watchers();
        }
    }

    /// The monitor retries a failed start even when no more pins change.
    pub(super) fn retry_pin_writer(&self) -> bool {
        use std::sync::atomic::Ordering;
        if self.pin_changes.retry_writer.swap(false, Ordering::SeqCst) {
            self.ensure_pin_writer();
        }
        self.pin_changes.retry_writer.load(Ordering::SeqCst)
    }
}

/// The changes `p` counts of pin `name` as they are written, with the marks people put on them
/// while they were counted: an event for each of `ends` ([`Counts::ends`]), up to that many of
/// them. Each says its last change's number (`counted_to`), and how many of its last a person
/// made themselves (`own_last`): a mark that was on its way while it was written finds what of it
/// that person had seen ([`crate::db::Db::pin_events_shown`]). And it says each row a person was
/// given it on while it was counted (`shown_on`).
fn changed_events(name: &str, p: &Counts, ends: Vec<usize>) -> Vec<PinEvent> {
    let n = p.made.len();
    let mut from = 0;
    let event = |to: usize| {
        let part = std::mem::replace(&mut from, to)..to;
        let by = p.made.by_in(part.clone()).next_back()?;
        let title = p.made.title_of(to);
        // (Said to be its last changer's only where every change in it was theirs, and seen by
        // them as it is written only then.)
        let alone = p.made.alone(part.clone());
        let count = u32::try_from(part.len()).unwrap_or(u32::MAX);
        let mut payload = serde_json::json!({ "name": name, "title": title, "count": count, "first_ms": p.made.at[part.start], "last_ms": p.made.at[to - 1], "by_others_too": alone.is_none() });
        if let Some(person) = by.person.as_deref() {
            payload["own_last"] = p.made.own_last(part, person).into();
        }
        let on: Vec<u64> = p.on.iter().filter(|(_, given)| **given >= to).map(|(on, _)| *on).collect();
        if !on.is_empty() {
            payload["shown_on"] = on.into();
        }
        let marks = p.marked.iter().map(|(person, m)| PinMark {
            person: person.clone(),
            seen: match m.seen {
                // (Made new again: the whole run, by the last part's mark.)
                Some(0) => (to == n).then_some(false),
                Some(k) => (k >= to).then_some(true),
                None => None,
            },
            archived: (m.archived >= to).then_some(true),
            unread: (m.unread && to == n).then_some(true),
            looked: m.looked > 0 && p.made.seen_with_own(m.looked, person) >= to,
        });
        Some(PinEvent {
            kind: EventKind::PinChanged,
            agent_id: by.agent_id.clone(),
            handle: by.handle.clone(),
            summary: changed_line(alone.as_deref(), &said_by(by), title, count),
            payload: by.said_in(payload),
            to: p.to? - (n - to) as u64,
            marks: marks.filter(|m| m.seen.is_some() || m.archived.is_some() || m.unread.is_some() || m.looked).collect(),
        })
    };
    ends.into_iter().filter_map(event).collect()
}

/// What a pin's ask says, in Activity and its note: `who` asks the person to look at pin
/// `title`, or (`waits`) its kind's data waits on their answer or approval, with `why`.
fn pin_ask_line(who: &str, title: &str, why: &str, waits: Option<olo_armada_proto::PinWaitsOn>) -> String {
    use olo_armada_proto::PinWaitsOn;
    let line = match waits {
        Some(PinWaitsOn::Answer) => format!("{who} waits for your answer on the pin “{title}”"),
        Some(PinWaitsOn::Approval) => format!("{who} waits for your approval of the pin “{title}”"),
        _ => format!("{who} asks you to look at the pin “{title}”"),
    };
    if why.is_empty() { line } else { format!("{line}: {why}") }
}

fn said_by(by: &Actor) -> String {
    by.handle.clone().or_else(|| by.person.clone()).unwrap_or_else(|| "someone".into())
}

/// Activity's requests: a page of a tree's list, and a person's marks on it.
pub(crate) fn request(engine: &ArmadaEngine, who: &Who, caller: &CallerContext, req: Request) -> Result<ResponseData, (String, String)> {
    let dbe = |e: crate::db::DbError| e.refusal();
    match req {
        Request::ActivityList { tree_id, kinds, archived, before_seq, limit, news_after, sort, skip, counts } => {
            let asked = Asked { kinds: &kinds, archived, before_seq, limit, news_after, sort, skip, find: None, counts, fresh: HashSet::new() };
            Ok(ResponseData::Activity(engine.activity_page(who, caller, &tree_id, &asked).map_err(dbe)?))
        }
        Request::ActivitySearch { tree_id, find, kinds, archived, before_seq, limit, news_after, sort, skip, counts, fresh } => {
            find.check().map_err(|why| ("bad_find".to_owned(), why.to_string()))?;
            if fresh.len() > FIND_MOST {
                return Err(("too_many".into(), format!("at most {FIND_MOST} items are given as still new (a search finds no more): {} were given", fresh.len())));
            }
            // (The kinds are the request's or the search's `kind:`; the archived are asked
            // for by either.)
            if !kinds.is_empty() && !find.kinds.is_empty() {
                return Err(("bad_find".into(), "the kinds to list are given twice, beside the search (--kind) and in it (kind:): give them in one".into()));
            }
            // (What is new or seen is a person's: an agent has no marks to find by.)
            if matches!(who, Who::Agent(_)) && find.asks_seen() {
                return Err(("persons_marks".into(), "what is new or seen in Activity is a person's: an agent has no marks to search by (is:new, is:seen)".into()));
            }
            let mut find = find.lowered();
            find.kinds.extend(kinds);
            find.archived |= archived;
            let asked =
                Asked { kinds: &find.kinds, archived: find.archived, before_seq, limit, news_after, sort, skip, find: (!find.is_empty()).then_some(&find), counts, fresh: fresh.into_iter().collect() };
            Ok(ResponseData::Activity(engine.activity_page(who, caller, &tree_id, &asked).map_err(dbe)?))
        }
        Request::ActivityShow { tree_id, seqs } => Ok(ResponseData::ActivityShown(engine.activity_show(who, caller, &tree_id, &seqs)?)),
        Request::ActivityMark { tree_id, seqs, seen, archived, counted_to, unread } => {
            if matches!(who, Who::Agent(_)) {
                return Err(("persons_marks".into(), "what is seen and archived in Activity is a person's: an agent has no marks".into()));
            }
            // (No more than a list reaches: a mark is one transaction, held as long as it has
            // events to mark.)
            if seqs.len() > ACTIVITY_REACH {
                return Err(("too_many".into(), format!("at most {ACTIVITY_REACH} items are marked at once (a list reaches no more): {} were given", seqs.len())));
            }
            // A first local mark would make a failed copy look like an
            // existing set of personal marks on the next attempt.
            let person = engine.person_with_marks(caller).map_err(dbe)?;
            let turn = engine.pin_changes.marks_turn(&tree_id, &person, seqs, counted_to.as_deref());
            // (A look, which an app sends for whatever it shows, writes nothing: it is kept
            // with what is counted.)
            let looks = (seen, archived, unread) == (Some(true), None, None);
            let kept = if looks { engine.looks_at(&turn).map_err(dbe)? } else { HashSet::new() };
            let pins = if looks { Vec::new() } else { engine.write_marked(&turn).map_err(dbe)? };
            let (mut seqs, mut past) = turn.on();
            // (What was counted as the person was shown it, and written while their mark was on
            // its way, is marked with it: an event of its own by now, which it can't name. And a
            // change listed before the pin that shows it had come is left new.)
            if let Some(counted_to) = counted_to.as_deref().filter(|c| !c.is_empty()) {
                let (shown, next) = engine.db.pin_events_shown(&tree_id, &person, &Vec::from_iter(seqs), counted_to).map_err(dbe)?;
                seqs = shown.into_iter().collect();
                past.extend(next);
            }
            let saved = engine.db.mark_activity_before(&tree_id, &person, &Vec::from_iter(seqs.iter().copied()), seen, archived, unread, &past).map_err(dbe)?;
            // (Kept unread, it is new again; archived, it is seen, as the marks on events are.)
            let (seen, unread) = if archived == Some(true) { (Some(true), Some(false)) } else { (if unread == Some(true) { Some(false) } else { seen }, unread) };
            engine.counted_marked(&turn, &seqs, &kept, saved, (seen, archived, unread));
            if archived.is_some() {
                pins.iter().for_each(|pin| engine.archived_now(&turn.turn, pin));
            }
            Ok(ResponseData::Ok)
        }
        Request::ActivityDetail { tree_id, seq } => Ok(ResponseData::ActivityDetail(engine.activity_detail(who, caller, &tree_id, seq)?)),
        _ => Err(("bad_request".into(), "not an Activity request".into())),
    }
}

/// What a page is asked for ([`Request::ActivityList`]), and what a search finds by
/// ([`Request::ActivitySearch`]).
struct Asked<'a> {
    kinds: &'a [ActivityKind],
    archived: bool,
    before_seq: Option<u64>,
    limit: u32,
    news_after: Option<u64>,
    sort: Option<ActivitySort>,
    skip: u32,
    find: Option<&'a ActivityFind>,
    /// Its page says how many items the list has of each kind and who.
    counts: bool,
    /// The items the app that asks still draws new, though marked seen: a search's `is:new`
    /// finds them.
    fresh: HashSet<u64>,
}

/// Listed events a step of a search reads ([`crate::db::Db::activity_find_step`]): one read
/// that holds a connection of the readers' a few milliseconds, however long the history.
const FIND_STEP: usize = 2_000;

/// An item as the list first knows it, from its events' Activity columns and marks alone:
/// enough to filter, count and page every item the list reaches; its words are read for
/// those a page shows.
struct Row {
    seq: u64,
    kind: ActivityKind,
    /// The agent it is of (who may see it).
    by: Option<String>,
    /// What its event is about ([`act`]): an approval's, a question's or a decision's id,
    /// where it asks one (whoever answered it is said with it).
    key: Option<String>,
    seen: bool,
    archived: bool,
    /// How far the changes of its pin go that it counts, to a person.
    counted_to: Option<u64>,
    /// The person keeps it unread: no seen mark is put on it as they look.
    kept_unread: bool,
    /// They have looked at all of it since: its pin is not new to them, though the row is.
    looked: bool,
    /// It is a message ([`olo_armada_proto::replies`]), and between whom.
    message: Option<Between>,
    of: Of,
}

/// Who a message is between, as far as a list needs to know it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Between {
    /// A person's, to an agent.
    Asked,
    /// An agent's reply to person `to`: to whoever asks for the list, where `mine`.
    Answered { to: String, mine: bool },
    /// An agent's, to another.
    Agents,
}

impl Row {
    fn checks_writer(&self) -> bool {
        matches!(self.kind, ActivityKind::File | ActivityKind::Pin | ActivityKind::Job) || (self.kind == ActivityKind::WantsYou && self.key.as_deref().is_some_and(|key| key.starts_with("pin-ask:")))
    }

    /// Whether it is listed only for the record, no news: what people did, a finished update
    /// of the host's Olo, and a message that is no reply to the person who asks.
    fn quiet(&self) -> bool {
        match self.kind {
            ActivityKind::People => true,
            ActivityKind::Message => !self.is_reply_to_asker(),
            _ => self.key.as_deref().is_some_and(|k| k.starts_with("host_update:updated:")),
        }
    }

    fn is_reply_to_asker(&self) -> bool {
        matches!(self.message, Some(Between::Answered { mine: true, .. }))
    }

    /// Whether a list of `kinds` (none: every kind) has it. Messages has every message,
    /// people's too; a list of every kind leaves out those between agents.
    fn is_of(&self, kinds: &[ActivityKind]) -> bool {
        match kinds {
            [] => !matches!(self.message, Some(Between::Agents)),
            _ => kinds.contains(&self.kind) || (self.message.is_some() && kinds.contains(&ActivityKind::Message)),
        }
    }

    /// Whether the tab's count has it while it isn't seen, being listed. What the person keeps
    /// unread is counted whatever it is (what people did can't be).
    fn counts(&self) -> bool {
        !self.quiet() || self.kept_unread
    }
}

/// A pin's newest change where it isn't its row's event: who made it, the pin's title by it,
/// and when.
#[derive(Clone)]
struct Latest {
    by: Actor,
    title: String,
    at_ms: i64,
}

impl Latest {
    /// The last of those written as event `ev`.
    fn of(ev: &ArmadaEvent) -> Self {
        let named = person_named(ev).filter(|_| ev.handle.is_none());
        let (person, known) = named.map_or((None, None), |p| (Some(p.name), p.known_by));
        let at_ms = ev.payload.get("last_ms").and_then(|v| v.as_i64()).filter(|at| *at > 0).unwrap_or(ev.ts);
        Self { by: Actor { handle: ev.handle.clone(), agent_id: ev.agent_id.clone(), person, known }, title: text(ev, "title"), at_ms }
    }
}

#[derive(Clone)]
enum Of {
    /// Made from its event.
    Event,
    /// A pin's changes in a row: how many, from when (the event whose `first_ms` it is), who
    /// made them all where one did, the person who made the last where one did, and the last
    /// where it is counted, not yet written, or written since the row was shown (else the
    /// row's event).
    Run { count: u64, since: u64, pending_ms: Option<i64>, alone: Option<String>, person: Option<String>, last: Option<Latest> },
    /// A top-level agent waiting for its person.
    Waiting,
}

/// What the page's items need of the tree as it is now: names and states, never a record.
#[derive(Default)]
struct Now {
    agents: HashMap<String, AgentNow>,
    /// The agents whose run is cut off from the daemon now ([`crate::endpoints::Endpoint::cut_off`]).
    cut_off: HashSet<String>,
    /// The page's files still on the host, whole; and the ids of all of them.
    files: HashMap<String, olo_armada_proto::files::Delivery>,
    file_ids: HashSet<String>,
    pins: HashSet<String>,
    /// The asks of the tree's pins that stand now (`pin-ask:ID`'s ID), each with its why as
    /// it is now: an ask's item is open while it stands, in its latest words.
    pin_asks: HashMap<String, String>,
    decisions: HashSet<String>,
    /// Who answered each approval, question and decision of the page, where a person did.
    answers: HashMap<String, (u64, PersonNamed)>,
    /// Message ids named by unknown-screen stall items on this page that are still undelivered.
    kept_msg_ids: HashSet<String>,
    /// Latest movement or lifecycle event seq per `agent_id` for stalled agents on this page.
    moved_seq: HashMap<String, u64>,
    /// Highest unknown-screen stall seq already cleared by movement in the live run per handle.
    stall_cleared_seq: HashMap<String, u64>,
    /// Handles whose live PTY is currently at its harness's input prompt.
    at_prompt: HashSet<String>,
    /// Current host pieces snapshot so resolved host-update items show as answered.
    host_pieces: Option<olo_armada_proto::HostPiecesStatus>,
}

impl ArmadaEngine {
    /// What a person did to agent `handle` of `tree` that makes no event of its own
    /// ([`EventKind::PersonActed`]: stopped, removed, a setting changed, …), `what` its
    /// payload's own part (`did`, a word, and what goes with it) and `line` what they did,
    /// said after their name ("turned Auto Approve on for b-api"); `about` what it is about
    /// where it isn't the agent (a question's id). Written only where `by` is a person: an
    /// agent's acts are said by their own events, and the daemon's own (Auto Approve's
    /// answer, Keep It Going's nudge) are no person's.
    pub(crate) fn person_acted(&self, tree: &str, handle: &str, by: &Actor, about: Option<&str>, line: &str, what: serde_json::Value) {
        self.person_did(tree, Some(handle), by, about.unwrap_or(handle), line, what);
    }

    /// What a person did to project `tree` itself, no agent's ([`EventKind::PersonActed`],
    /// about `project:TREE`, which no handle can be): made it, renamed it, gave it another
    /// folder, made or changed it from a manifest. As [`Self::person_acted`], written only
    /// where `by` is a person (the daemon's own settle of the old tree of terminals is no
    /// one's); its item goes to no agent when pressed, there being none it is about.
    pub(crate) fn person_acted_on_project(&self, tree: &str, by: &Actor, line: &str, what: serde_json::Value) {
        let created = what["did"] == "made";
        self.person_did(tree, None, by, &format!("project:{tree}"), line, what);
        if created {
            self.announce_existing_holds(tree);
        }
    }

    fn person_did(&self, tree: &str, handle: Option<&str>, by: &Actor, about: &str, line: &str, what: serde_json::Value) {
        let Some(person) = by.person.as_deref() else { return };
        let mut payload = by.said_in(serde_json::json!({ "about": about }));
        if let (Some(map), serde_json::Value::Object(what)) = (payload.as_object_mut(), what) {
            map.extend(what);
        }
        let agent_id = handle.and_then(|h| self.db.get_agent(tree, h).ok()).map(|a| a.agent_id);
        let _ = self.emit(tree, agent_id.as_deref(), handle, EventKind::PersonActed, format!("{person} {line}"), payload, None);
    }

    /// An older database's history read for Activity, once after an update, on a thread of
    /// its own, once the daemon answers ([`crate::db::Db::fill_activity_step`]): a step at a
    /// time, the database's lock let go between them, apps told how far it has come at most
    /// once a second and as it ends (`ServerPush::ActivityRead`), when they ask their lists
    /// again. Then, on the same thread, the words a search reads stored for the events
    /// written before a build that stores them with each, newest first
    /// ([`crate::db::Db::fill_activity_text_step`]): a search by words or who meanwhile finds
    /// what has them and says how far the rest has come, and the apps are told once, as it
    /// ends, to ask again. Last, the messages an earlier build wrote
    /// ([`crate::db::Db::fill_messages_step`]), the apps told once more where there were any.
    /// Nothing where there is none to read. A step that fails stops it, said in the journal:
    /// the next start goes on from the last step done.
    pub fn start_activity_read(self: &std::sync::Arc<Self>) {
        let reading = self.db.activity_filling();
        let words = self.db.activity_text_reading();
        let messages = self.db.messages_to_read().unwrap_or(0) > 0;
        if reading.is_none() && words.is_none() && !messages {
            return;
        }
        let me = std::sync::Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("armada-activity-read".into()).spawn(move || {
            if let Some((_, of)) = reading {
                let started = Instant::now();
                let mut state = crate::db::FillState::default();
                let mut told = Instant::now();
                loop {
                    let Some(eng) = me.upgrade() else { return };
                    match eng.db.fill_activity_step(&mut state, crate::db::FILL_BATCH) {
                        Ok(true) => {
                            if told.elapsed() >= Duration::from_secs(1)
                                && let Some((read, of)) = eng.db.activity_filling()
                            {
                                eng.broadcast(ServerPush::ActivityRead { read, of });
                                told = Instant::now();
                            }
                        }
                        Ok(false) => {
                            eng.broadcast(ServerPush::ActivityRead { read: of, of });
                            tracing::info!(events = of, secs = started.elapsed().as_secs_f64(), "read the history for Activity");
                            break;
                        }
                        Err(e) => {
                            tracing::warn!("reading the history for Activity stopped: {e}; the next start goes on from where it stopped");
                            return;
                        }
                    }
                    drop(eng);
                    // (Whoever waits on the lock has it first.)
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let started = Instant::now();
            while let Some((_, of)) = words {
                let Some(eng) = me.upgrade() else { return };
                match eng.db.fill_activity_text_step(crate::db::FILL_BATCH) {
                    Ok(true) => {}
                    Ok(false) => {
                        eng.broadcast(ServerPush::ActivityRead { read: of, of });
                        tracing::info!(secs = started.elapsed().as_secs_f64(), "stored the words a search of Activity reads");
                        break;
                    }
                    Err(e) => {
                        tracing::warn!("storing the words a search of Activity reads stopped: {e}; the next start goes on from where it stopped");
                        return;
                    }
                }
                drop(eng);
                std::thread::sleep(Duration::from_millis(1));
            }
            // (An earlier build's messages, last: a search finds them by the words stored here.)
            if !messages {
                return;
            }
            let started = Instant::now();
            let mut found = 0;
            loop {
                let Some(eng) = me.upgrade() else { return };
                match eng.db.fill_messages_step(crate::db::FILL_BATCH) {
                    Ok((left, changed)) => {
                        found += changed;
                        // (What this build wrote since its last start is as it should be: the
                        // apps have nothing to ask again for.)
                        if !left && found > 0 {
                            eng.broadcast(ServerPush::ActivityRead { read: 1, of: 1 });
                            tracing::info!(messages = found, secs = started.elapsed().as_secs_f64(), "read the history for its messages");
                        }
                        if !left {
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("reading the history for its messages stopped: {e}; the next start goes on from where it stopped");
                        return;
                    }
                }
                drop(eng);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    }

    /// Standing per-handle lookup keys fetched past [`ACTIVITY_REACH`] on full pages:
    /// unsure conversations and repeat or failed Codex content-filter stops waiting for a person.
    pub(super) fn activity_choosing_keys(&self, tree: &str, agents: &HashMap<String, AgentNow>) -> Vec<String> {
        agents
            .values()
            .filter(|a| a.unsure_at_ms.is_some())
            .map(|a| format!("conversation:{}", a.handle))
            .chain(
                agents
                    .values()
                    .filter(|a| {
                        matches!(a.state, AgentState::ContentFiltered { .. })
                            || (!runs_again(Some(&a.state))
                                && self
                                    .codex_filter_episode(tree, &a.handle, &a.agent_id)
                                    .is_some_and(|ep| ep.phase == super::codex_filter_handover::Phase::StoppedForHuman))
                    })
                    .map(|a| format!("codex_filter_handover:{}", a.handle)),
            )
            .collect()
    }

    /// An answer to a person, begun.
    fn begin_answer(&self) -> Answer<'_> {
        Answer { engine: self, n: self.pin_changes.answers.fetch_add(1, std::sync::atomic::Ordering::Relaxed), read: Vec::new() }
    }

    /// Pin `name`'s run of changes, where its newest event is one of them
    /// ([`crate::db::Db::pin_run`]), and those still counted, not yet written, as `marks_of`
    /// stands to them: how many, how many they have seen, when the first they haven't came,
    /// the event they are shown on, who made those they haven't seen (all, where they have)
    /// where one did, and the last.
    /// Read in one turn: changes being written are waited for, and are in the run.
    fn pin_run_now(&self, tree: &str, marks_of: &str, name: &str, answer: Option<&mut Answer<'_>>) -> Result<Option<(crate::db::PinRun, Option<Counting>)>, crate::db::DbError> {
        let _turn = self.pin_changes.list_turn();
        #[cfg(test)]
        {
            let lists = self.pin_changes.lists.lock().unwrap().take();
            if let Some(f) = lists {
                f();
            }
        }
        let Some(run) = self.db.pin_run(tree, marks_of, name)? else { return Ok(None) };
        let counted = self.counting(tree, marks_of, name, &run, None, answer);
        Ok(Some((run, counted)))
    }

    /// Pin `name`'s run as its row on event `seq` says it, a reference to which was copied:
    /// with all that is counted where that is its newest ([`Self::pin_run_now`]); else, or where
    /// the pin is gone (not `there`), with those made next that a person was given on it while
    /// they were counted, written since or still to be. None where none were.
    /// Read in one turn too: any of them is in the run or among those to be written. It writes
    /// nothing: those their events don't say yet are read from here.
    fn pin_run_shown(
        &self,
        tree: &str,
        marks_of: &str,
        name: &str,
        seq: u64,
        there: bool,
        answer: Option<&mut Answer<'_>>,
    ) -> Result<Option<(crate::db::PinRun, Option<Counting>)>, crate::db::DbError> {
        let _turn = self.pin_changes.list_turn();
        let newest = self.db.pin_run(tree, marks_of, name)?;
        let (to, on) = match &newest {
            // (Gone, its last changes and its removal may still wait to be written.)
            Some(run) if run.head.seq == seq => (seq, (!there).then_some(seq)),
            _ => {
                // (Read first: each is let go of only once its event says it.)
                let unsaid: HashSet<u64> = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner()).shown.range((seq, 0)..=(seq, u64::MAX)).map(|(_, change)| *change).collect();
                match self.db.pin_changes_shown_on(tree, name, seq, &unsaid)? {
                    Some(to) => (to, Some(seq)),
                    None => return Ok(None),
                }
            }
        };
        match newest.filter(|run| run.head.seq == to) {
            Some(run) => {
                let counted = self.counting(tree, marks_of, name, &run, on, answer);
                Ok((on != Some(to) || counted.is_some()).then_some((run, counted)))
            }
            None => Ok(self.db.pin_run_to(tree, marks_of, name, to)?.map(|run| (run, None))),
        }
    }

    /// What is counted of pin `name` on `run`, its newest, as `marks_of` stands to it
    /// ([`Self::pin_run_now`]), or those of it a person was given on event `on`'s row. What none
    /// was given there yet is, once `answer` is, where it is for one.
    fn counting(&self, tree: &str, marks_of: &str, name: &str, run: &crate::db::PinRun, on: Option<u64>, answer: Option<&mut Answer<'_>>) -> Option<Counting> {
        let mut pending = self.pin_changes.pending.lock().unwrap_or_else(|e| e.into_inner());
        let p = pending.counted.get_mut(&(tree.to_owned(), name.to_owned()))?;
        p.on_item()?;
        // (On no event known, they couldn't be written, nor the pin's newest read. This is it:
        // they are on it from here on, given to anyone or not, and a mark on it is on them
        // though retention takes it next.)
        if p.last_seq.is_none() {
            p.be_on(run.head.seq);
        }
        let last_seq = p.last_seq;
        let counts = p.on_item_mut()?;
        let (made, all) = (&counts.made, counts.made.len());
        let n = on.map_or(all, |on| counts.on.get(&on).copied().unwrap_or(0));
        let by = made.by_in(0..n).next_back()?.clone();
        let last = Latest { by, title: made.title_of(n).to_owned(), at_ms: made.at[n - 1] };
        // (On a row that is new to them all are, and where they made them so. On one that isn't,
        // their own first ones aren't.)
        let marked = counts.marked.get(marks_of);
        let seen = match marked.and_then(|m| m.seen) {
            _ if run.unseen > 0 => 0,
            Some(0) => 0,
            seen => made.seen_with_own(0, marks_of).max(seen.unwrap_or(0)).min(n),
        };
        // (Who made those they haven't seen, or all of them where there are none.)
        let from = if seen < n { seen } else { 0 };
        let counting = Counting {
            n: n as u64,
            seen: seen as u64,
            from_ms: made.at[from],
            last_seq,
            alone: made.alone(from..n),
            archived: made.seen_with_own(marked.map_or(0, |m| m.archived), marks_of) == all,
            kept_unread: marked.is_some_and(|m| m.unread),
            looked: made.seen_with_own(marked.map_or(0, |m| m.looked), marks_of) == all,
            to: counts.to.map(|to| to - (all - n) as u64),
            last,
        };
        let given = counts.on.get(&run.head.seq).is_some_and(|given| *given == all);
        if let Some(answer) = answer.filter(|_| on.is_none() && last_seq == Some(run.head.seq) && !given) {
            counts.answering.insert(answer.n, First { on: run.head.seq, n });
            answer.read.push((tree.to_owned(), name.to_owned()));
        }
        Some(counting)
    }

    /// The tree as a page's items are said by ([`Now`]): its agents, files, pins, asks and
    /// decisions by name and state, and which agents are cut off; never their records. What
    /// the page's own items need besides is put on it as they are said ([`Self::say_items`]).
    fn tree_now(&self, tree: &str, agents: HashMap<String, AgentNow>, file_ids: HashSet<String>, pins: HashSet<String>, pin_asks: HashMap<String, String>, decisions: HashSet<String>) -> Now {
        let cut_off = agents.keys().filter(|h| self.endpoints.get(tree, h).is_some_and(|ep| ep.cut_off().is_some())).cloned().collect();
        Now { agents, cut_off, file_ids, pins, pin_asks, decisions, host_pieces: self.host_sync.snapshot(), ..Now::default() }
    }

    /// Of `rows`, what `who` may be shown, as they are to it: none of what people did to an
    /// app below the wire's level 3, which would list each as an item it can't say and count
    /// it; to an agent not the tree's lead, what it and the agents below it did, with no marks
    /// (an agent has none); and to a person, an archived job's items seen, its archive being
    /// the project's, not one person's mark, but for those they keep unread. `jobs_archived`
    /// keeps the archived jobs once read.
    #[allow(clippy::too_many_arguments)]
    fn rows_seen_by(
        &self,
        who: &Who,
        caller: &CallerContext,
        tree: &str,
        agents: &HashMap<String, AgentNow>,
        marked: bool,
        jobs_archived: &mut Option<HashSet<String>>,
        rows: &mut Vec<Row>,
    ) -> Result<(), crate::db::DbError> {
        #[cfg(test)]
        if let Some(before) = self.before_rows_seen.lock().unwrap().as_mut() {
            before();
        }
        let lead = matches!(who, Who::Agent(_)).then(|| self.tree_owner(tree)).flatten();
        let may = messages_read_by(who, lead.as_deref(), agents);
        // (A message from before replies, not read as one when these rows were, is among what
        // people did by its agent's name, which another agent can have by now: known by its
        // event.)
        let (older, ends, writers) = match &may {
            MayRead::All => Default::default(),
            MayRead::Of(_) => {
                let of = |which: &dyn Fn(&&Row) -> bool| rows.iter().filter(which).map(|r| r.seq).collect::<Vec<_>>();
                let older = self.db.messages_among(&of(&|r| r.message.is_none() && r.kind == ActivityKind::People))?;
                let ends = self.db.message_ends(&of(&|r| r.message.is_some() || older.contains(&r.seq)))?;
                let writers = self.db.activity_writers(tree, &of(&|r| r.checks_writer()))?;
                (older, ends, writers)
            }
        };
        rows.retain(|r| {
            if r.message.is_some() || older.contains(&r.seq) {
                reaches(caller, r.kind) && (matches!(may, MayRead::All) || ends.get(&r.seq).is_some_and(|ends| may.message(ends)))
            } else {
                let writer = match &r.of {
                    Of::Run { last: Some(last), .. } => last.by.agent_id.as_ref(),
                    _ => writers.get(&r.seq),
                };
                let by = r.by.as_deref();
                sees(who, caller, lead.as_deref(), agents, r.kind, by) && (!r.checks_writer() || written_below(who, &may, by, writer))
            }
        });
        let person = matches!(who, Who::Person).then(|| self.person_of(caller));
        for r in rows.iter_mut() {
            if let Some(Between::Answered { to, mine }) = &mut r.message {
                *mine = person.as_ref() == Some(to);
            }
            // (Only a reply to the person is new to them.)
            if r.kind == ActivityKind::Message && !r.is_reply_to_asker() {
                r.seen = true;
            }
        }
        if !marked {
            for r in rows.iter_mut() {
                (r.seen, r.archived, r.kept_unread) = (false, false, false);
            }
        }
        if marked && rows.iter().any(|r| r.kind == ActivityKind::Job) {
            let archived = match jobs_archived {
                Some(archived) => archived,
                None => jobs_archived.insert(self.db.archived_job_ids(tree)?),
            };
            for r in rows.iter_mut().filter(|r| r.kind == ActivityKind::Job && r.key.as_deref().is_some_and(|id| archived.contains(id))) {
                r.seen = !r.kept_unread;
            }
        }
        Ok(())
    }

    /// Event `ev` as `who` may read it: the line of an unknown-screen notice can name the
    /// sender and quote the held message, hidden wherever Watch hides them.
    fn seen_as(&self, who: &Who, mut ev: ArmadaEvent) -> (u64, ArmadaEvent) {
        if let Who::Agent(me) = who {
            self.unknown_screen_event_as_seen(me, &mut ev);
        }
        (ev.seq, ev)
    }

    /// A page of `tree`'s Activity for `who` ([`Request::ActivityList`]), or what a search
    /// of its whole history finds ([`Request::ActivitySearch`], `asked.find`). Every item the
    /// list reaches is known first by its event's Activity columns and the person's marks
    /// (read by their own index, never past them, whatever else the tree has done), so the
    /// counts are whole; then what `who` may see is kept, the page is cut, and only the
    /// page's events are read whole and said. Names and states of the tree's agents, pins,
    /// decisions and files are read, never their records; the lock is taken by each read
    /// alone, and the words are made after it.
    fn activity_page(&self, who: &Who, caller: &CallerContext, tree: &str, asked: &Asked<'_>) -> Result<ActivityPage, crate::db::DbError> {
        // (An older history still being read, once after an update: nothing listed from part
        // of it, and how far it has come said.)
        if let Some((read, of)) = self.db.activity_filling() {
            return Ok(ActivityPage { marked: matches!(who, Who::Person), reading: Some(ActivityReading { read, of }), ..ActivityPage::default() });
        }
        let person = matches!(who, Who::Person).then(|| self.person_of(caller));
        // (An agent's marks are no one's: read as a name no person has.)
        let marks_of = person.as_deref().unwrap_or("\u{0}");
        let agents: HashMap<String, AgentNow> = self.db.agents_now(tree)?.into_iter().map(|a| (a.handle.clone(), a)).collect();
        let file_ids = self.db.delivery_ids_of(tree)?;
        let decisions = self.db.decision_ids(tree)?;
        let pins = self.db.pin_names(tree)?;
        let pin_asks = self.db.pin_asks(tree)?;
        let reach = self.db.activity_reach(tree, marks_of, ACTIVITY_REACH)?;
        // (Where a full reach ends: what is older is listed only where something keeps it.)
        let floor = if reach.len() == ACTIVITY_REACH { reach.last().map_or(0, |r| r.seq) } else { 0 };
        let mut rows: Vec<Row> = Vec::with_capacity(reach.len() + pins.len());
        let mut keys: HashSet<(String, String)> = HashSet::new();
        for r in reach {
            take(&mut rows, &mut keys, r);
        }
        // (What is still asked of the person, or still on the host, is listed however far
        // back it was: a decision under Decisions, an approval or a question its agent stands
        // on, a file. Past the reach, by what it is about. So is what they keep unread, by
        // its mark: it is in the tab's count, and is found where that is looked for.)
        if floor > 0 {
            let choosing = self.activity_choosing_keys(tree, &agents);
            let standing: Vec<&str> = agents
                .values()
                .filter_map(|a| match &a.state {
                    AgentState::WaitingApproval(b) => Some(b.approval_id.as_str()),
                    AgentState::WaitingQuestion(q) | AgentState::QueuedQuestion(q) => Some(q.question_id.as_str()),
                    _ => None,
                })
                .chain(decisions.iter().map(String::as_str))
                .chain(choosing.iter().map(String::as_str))
                .filter(|k| !keys.contains(&(act::WANTS.to_owned(), (*k).to_owned())))
                .collect();
            let files: Vec<&str> = file_ids.iter().map(String::as_str).filter(|k| !keys.contains(&(act::FILE.to_owned(), (*k).to_owned()))).collect();
            let mut older = self.db.activity_by_keys(tree, marks_of, act::WANTS, &standing)?;
            older.extend(self.db.activity_by_keys(tree, marks_of, act::FILE, &files)?);
            let had: HashSet<u64> = older.iter().map(|r| r.seq).collect();
            older.extend(self.db.activity_kept_unread(tree, marks_of, floor)?.into_iter().filter(|r| !had.contains(&r.seq)));
            for r in older {
                take(&mut rows, &mut keys, r);
            }
        }
        // (A pin's changes in a row, nothing else of that pin between them, are one item:
        // new while any is unseen, its count of those while there are any, of all of them
        // otherwise. What is counted and not yet written is on it too.)
        let mut answer = person.is_some().then(|| self.begin_answer());
        for name in &pins {
            let Some((run, counted)) = self.pin_run_now(tree, marks_of, name, answer.as_mut())? else { continue };
            rows.push(pin_row(name, run, counted.as_ref(), person.is_some()));
        }
        // (A top-level agent, whose lead is the person, waiting for them: one item while it
        // does, its newest turn's end.)
        let waiting: Vec<&str> = agents.values().filter(|a| waits_for_person(a)).map(|a| a.handle.as_str()).collect();
        for r in self.db.activity_by_keys(tree, marks_of, act::IDLE, &waiting)? {
            rows.push(Row {
                seq: r.seq,
                kind: ActivityKind::Agent,
                by: r.handle,
                key: None,
                seen: r.seen,
                archived: r.archived,
                kept_unread: r.kept_unread,
                looked: r.looked,
                counted_to: None,
                message: None,
                of: Of::Waiting,
            });
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.seq));
        rows.dedup_by_key(|r| r.seq);
        let marked = person.is_some();
        let mut jobs_archived = None;
        self.rows_seen_by(who, caller, tree, &agents, marked, &mut jobs_archived, &mut rows)?;
        let newest = rows.first().map_or(0, |r| r.seq);
        // (The pins the person hasn't seen as they are, for the Pins tab: a pin there now
        // whose newest pinning (the add, as it is there) or run of changes isn't seen.)
        // (Two events a pin at most, its newest pinning and its run (`pin_run`, one a pin),
        // and the newest `PINS_NEW_MOST` pins: what one mark takes, the rest after.)
        let mut pins_new: Vec<olo_armada_proto::activity::PinNew> = Vec::new();
        if marked {
            let mut pinned: HashSet<&str> = HashSet::new();
            let mut listed: HashMap<&str, usize> = HashMap::new();
            // (None past the reach: an old pinning kept unread says nothing of the pin now.)
            for r in rows.iter().filter(|r| r.kind == ActivityKind::Pin && (r.seq >= floor || !matches!(r.of, Of::Event))) {
                let Some(name) = r.key.as_deref().filter(|n| pins.contains(*n)) else { continue };
                let added = matches!(r.of, Of::Event);
                // (Kept unread in Activity, a pin they have looked at since isn't new to them till
                // it changes.)
                if (added && !pinned.insert(name)) || r.seen || r.archived || (r.kept_unread && r.looked) {
                    continue;
                }
                let at = match listed.get(name) {
                    Some(&at) => at,
                    None if pins_new.len() >= olo_armada_proto::activity::PINS_NEW_MOST => continue,
                    None => {
                        listed.insert(name, pins_new.len());
                        pins_new.push(olo_armada_proto::activity::PinNew { name: name.to_owned(), ..Default::default() });
                        pins_new.len() - 1
                    }
                };
                pins_new[at].added |= added;
                pins_new[at].seqs.push(r.seq);
            }
            let numbers = self.pin_numbers(tree, pins_new.iter().map(|p| p.name.clone()).collect())?;
            pins_new.iter_mut().for_each(|p| p.counted_to = numbers.get(&p.name).copied());
        }
        // (The replies to the person they haven't seen, by the agent that wrote them, for the
        // sidebar's counts: the agent there now, not one of its name removed since.)
        let mut replies_new: Vec<olo_armada_proto::replies::RepliesNew> = Vec::new();
        let unseen_replies: Vec<&Row> = rows.iter().filter(|r| marked && r.is_reply_to_asker() && !r.seen && !r.archived).collect();
        let ends = self.db.message_ends(&unseen_replies.iter().map(|r| r.seq).collect::<Vec<_>>())?;
        for r in unseen_replies {
            let Some(handle) = r.by.as_deref() else { continue };
            let wrote = ends.get(&r.seq).and_then(|ends| ends[0].as_ref());
            if wrote.is_none() || wrote != agents.get(handle).map(|a| &a.agent_id) {
                continue;
            }
            match replies_new.iter_mut().find(|n| n.handle == handle) {
                Some(n) => n.seqs.push(r.seq),
                None => replies_new.push(olo_armada_proto::replies::RepliesNew { handle: handle.to_owned(), seqs: vec![r.seq] }),
            }
        }
        // (What people did is listed, not counted, nor told as news: the tab's count and its
        // notes are what concerns the person, and a person's doings are said to them as they
        // look.)
        // (What people did and completed host-update summaries are listed quietly: not counted
        // in unseen, till kept unread, or popped as news.)
        let unseen = rows.iter().filter(|r| marked && r.counts() && !r.seen && !r.archived).count() as u32;
        // (What is new since the app last heard, whatever its filter: its notes. A search's
        // too: the tab's count and notes are the whole list's while it is shown.)
        let news: Vec<&Row> = match asked.news_after {
            Some(after) if marked => rows.iter().take_while(|r| r.seq > after).filter(|r| !r.quiet() && !r.seen && !r.archived).take(NEWS_MAX).collect(),
            _ => Vec::new(),
        };
        // (What the tree is now, to say items by: the page's files and who answered its
        // asks are put on it once the page is known.)
        let mut now = self.tree_now(tree, agents, file_ids, pins, pin_asks, decisions);
        let mut events: HashMap<u64, ArmadaEvent> = HashMap::new();
        // (The items asked for: the list's, or what a search finds in the whole history the
        // tree keeps.)
        let found_rows: Vec<Row>;
        let mut messages: Vec<Row> = Vec::new();
        let mut found = None;
        let mut here: Vec<&Row> = match asked.find {
            // (Every message, as far back as a list reaches of them alone: those between
            // agents aren't in the list of every kind.)
            None if asked.kinds.contains(&ActivityKind::Message) => {
                for r in self.db.messages_listed(tree, marks_of, ACTIVITY_REACH)? {
                    take(&mut messages, &mut keys, r);
                }
                self.rows_seen_by(who, caller, tree, &now.agents, marked, &mut jobs_archived, &mut messages)?;
                let mut here: Vec<&Row> = rows.iter().filter(|r| r.message.is_none() && r.is_of(asked.kinds)).chain(&messages).filter(|r| r.archived == asked.archived).collect();
                here.sort_by_key(|r| std::cmp::Reverse(r.seq));
                here
            }
            None => rows.iter().filter(|r| r.archived == asked.archived && r.is_of(asked.kinds)).collect(),
            Some(find) => {
                // (How far the words are stored, read before they are searched: what is stored
                // while it searches may be missed, and is said to be. A search that reads no
                // words finds what has none.)
                let reading = if find.reads_words() { self.db.activity_text_reading() } else { None };
                let capped;
                (found_rows, capped) = self.find_rows(who, caller, tree, marks_of, marked, find, asked, &rows, &now, &mut jobs_archived, &mut events)?;
                found = Some(ActivityFound { capped, reading: reading.map(|(read, of)| ActivityReading { read, of }) });
                found_rows.iter().collect()
            }
        };
        let counts = if asked.counts { self.list_counts(who, caller, tree, person.as_deref(), &now.agents, &rows, floor)? } else { None };
        let total = here.len() as u32;
        let unseen_here = here.iter().filter(|r| marked && !r.seen).count() as u32;
        let limit = if asked.limit == 0 { ACTIVITY_PAGE_MAX } else { asked.limit.min(ACTIVITY_PAGE_MAX) } as usize;
        // (In the order a person chose, the whole list, and the page past the first `skip` of
        // it: by When, the list's own order, turned where up; by Who or What, every item said
        // first, its events read whole as a page's are, to be sorted by its words. No file's
        // delivery is read for it, a read for each: a file's note, said in its line on the
        // page, is no part of the order, and two files alike but for their notes go newest
        // first. Who answered an ask is said apart from its line and Who, and read for the
        // page alone.)
        match asked.sort {
            None => here.retain(|r| asked.before_seq.is_none_or(|b| r.seq < b)),
            Some(ActivitySort { by: ActivitySortBy::When, up }) => {
                if up {
                    here.reverse();
                }
            }
            Some(sort) => {
                let unread: Vec<u64> = seqs_of(here.iter().copied()).into_iter().filter(|s| !events.contains_key(s)).collect();
                events.extend(self.db.events_by_seqs(tree, &unread)?.into_iter().map(|ev| self.seen_as(who, ev)));
                let said: HashMap<u64, ActivityItem> = here.iter().filter_map(|r| Some((r.seq, item_of(r, &events, &now, false)?))).collect();
                // (One whose event is gone, removed between the reads, after the rest: its row
                // is left off the page as it would be in any order.)
                here.sort_by(|a, b| match (said.get(&a.seq), said.get(&b.seq)) {
                    (Some(x), Some(y)) => sort.cmp(x, y),
                    (x, y) => x.is_none().cmp(&y.is_none()).then(b.seq.cmp(&a.seq)),
                });
            }
        }
        let skip = if asked.sort.is_some() { asked.skip as usize } else { 0 };
        let mut page: Vec<&Row> = here.into_iter().skip(skip).take(limit + 1).collect();
        let more = page.len() > limit;
        page.truncate(limit);
        let (mut items, news) = self.say_items(who, tree, marks_of, marked, &mut now, &mut events, &page, &news, asked.news_after)?;
        // (Those the tab's count leaves out, seen or not: a search's older hits, and what is
        // listed for the record. What people did says so by its kind.)
        if marked {
            let counted: HashSet<u64> = rows.iter().filter(|r| r.counts()).map(|r| r.seq).collect();
            for item in items.iter_mut().filter(|i| i.kind != ActivityKind::People) {
                item.uncounted = !counted.contains(&item.seq);
            }
        }
        if let Some(answer) = answer {
            answer.given(items.iter().map(|i| i.seq).chain(pins_new.iter().flat_map(|p| p.seqs.iter().copied())));
        }
        Ok(ActivityPage { items, unseen, unseen_here, total, more, marked, news, newest, reading: None, pins_new, replies_new, found, counts })
    }

    /// How many items `tree` keeps, however far back, as its asker may see them, not archived,
    /// of each kind and by each who, and archived ([`ActivityPage::counts`]): what a search's
    /// filters show beside their values, and what it found is of. Those of `rows` (the whole
    /// list) one by one, and what is older than `floor`, where a full reach ends, by the
    /// counts kept of it ([`ArmadaEngine::older_counts`]): none till it has been counted. Who
    /// as the Who column says it: an agent's handle where the row is an agent's; else the
    /// person's name, read from the words stored for searching (no event read whole).
    #[allow(clippy::too_many_arguments)]
    fn list_counts(
        &self,
        who: &Who,
        caller: &CallerContext,
        tree: &str,
        person: Option<&str>,
        agents: &HashMap<String, AgentNow>,
        rows: &[Row],
        floor: u64,
    ) -> Result<Option<ActivityCounts>, crate::db::DbError> {
        let lead = matches!(who, Who::Agent(_)).then(|| self.tree_owner(tree)).flatten();
        let may = messages_read_by(who, lead.as_deref(), agents);
        let older = match floor {
            0 => Default::default(),
            // (Nor for an agent, while messages from before replies are counted by name alone.)
            _ if matches!(may, MayRead::Of(_)) && self.db.messages_to_read()? > 0 => return Ok(None),
            _ => match self.older_counts(tree, person, floor)? {
                Some(older) => older,
                None => return Ok(None),
            },
        };
        // (An older one listed for being asked or kept still is among the older ones counted.)
        let (gone, listed): (Vec<&Row>, Vec<&Row>) = rows.iter().filter(|r| r.seq >= floor || !matches!(r.of, Of::Event)).partition(|r| r.archived);
        let (mut all, mut archived) = (listed.len() as u32, gone.len() as u32);
        let mut kinds: Vec<(ActivityKind, u32)> = Vec::new();
        let mut by: std::collections::BTreeMap<String, u32> = Default::default();
        let mut whose = Vec::new();
        let messages = reaches(caller, ActivityKind::Message);
        let mut of_kind = |kind: ActivityKind, n: u32| match kinds.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, all)) => *all += n,
            None => kinds.push((kind, n)),
        };
        for r in &listed {
            of_kind(r.kind, 1);
            if messages && r.message == Some(Between::Asked) {
                of_kind(ActivityKind::Message, 1);
            }
            match r.by.as_ref().filter(|_| r.kind != ActivityKind::People) {
                Some(handle) => *by.entry(handle.clone()).or_default() += 1,
                // (A pin's changes have no words stored: the row says who made the newest.)
                None => match &r.of {
                    Of::Run { person: Some(person), .. } => *by.entry(person.clone()).or_default() += 1,
                    _ => whose.push(r.seq),
                },
            }
        }
        for who in self.db.activity_whos(&whose)?.into_values() {
            *by.entry(who).or_default() += 1;
        }
        let (kept, gone) = older;
        for (key, n) in &kept {
            let (act, handle, named, writer) = key;
            let Some(kind) = kind_of_act(act) else { continue };
            let handle = handle.as_deref().filter(|h| !h.starts_with('@'));
            if matches!(act.as_str(), act::FILE | act::PIN | act::JOB | crate::db::COUNT_PIN_ASK) && !written_below(who, &may, handle, writer.as_ref()) {
                continue;
            }
            // (Counted by name: an agent's own are counted by its id, below.)
            if matches!(may, MayRead::Of(_)) && [crate::db::COUNT_WROTE, crate::db::COUNT_REPLIED].contains(&act.as_str()) {
                continue;
            }
            if !sees(who, caller, lead.as_deref(), agents, kind, handle) {
                continue;
            }
            let gone = gone.get(key).copied().unwrap_or(0);
            let n = n.saturating_sub(gone);
            archived += gone;
            if n == 0 {
                continue;
            }
            all += n;
            of_kind(kind, n);
            if messages && act == crate::db::COUNT_WROTE {
                of_kind(ActivityKind::Message, n);
            }
            let name = handle.filter(|_| kind != ActivityKind::People).unwrap_or(named);
            if !name.is_empty() {
                *by.entry(name.to_owned()).or_default() += n;
            }
        }
        // (Those between agents, which only Messages lists, are in no other count.)
        match &may {
            MayRead::All if messages => of_kind(ActivityKind::Message, self.db.agents_messages_counted(tree, person)?),
            MayRead::All => {}
            MayRead::Of(ids) => {
                let (between, older) = self.db.messages_counted_of(tree, &ids.iter().map(String::as_str).collect::<Vec<_>>(), floor)?;
                for (wrote, name, n) in older {
                    let kind = if wrote { ActivityKind::People } else { ActivityKind::Message };
                    if !reaches(caller, kind) {
                        continue;
                    }
                    all += n;
                    of_kind(kind, n);
                    if messages && wrote {
                        of_kind(ActivityKind::Message, n);
                    }
                    if !name.is_empty() {
                        *by.entry(name).or_default() += n;
                    }
                }
                if messages {
                    of_kind(ActivityKind::Message, between);
                }
            }
        }
        kinds.retain(|(_, n)| *n > 0);
        let mut by: Vec<(String, u32)> = by.into_iter().collect();
        by.sort_by(|a, b| olo_armada_proto::activity::natural_cmp(&a.0, &b.0));
        Ok(Some(ActivityCounts { all, kinds, by, archived }))
    }

    /// How many items of `tree` are older than `floor`: all of them, and those `person`
    /// archived ([`crate::db::Db::activity_older`]). None till they have been counted, once
    /// since the daemon started and again when one of them changes: read from the disk, a
    /// long history takes seconds, and no list waits for it. A thread counts them, and the
    /// apps are told as it ends (`ServerPush::ActivityRead`), to ask their lists again.
    fn older_counts(&self, tree: &str, person: Option<&str>, floor: u64) -> Result<Option<(crate::db::ActCounts, crate::db::ActCounts)>, crate::db::DbError> {
        let kept = self.db.activity_older(tree, None, floor)?;
        let gone = person.map_or(Ok(Some(Default::default())), |p| self.db.activity_older(tree, Some(p), floor))?;
        let (all, theirs) = (kept.is_none(), gone.is_none());
        if let (Some(kept), Some(gone)) = (kept, gone) {
            return Ok(Some((kept, gone)));
        }
        if !self.db.older_to_count(tree, person) {
            return Ok(None);
        }
        let me = self.self_weak.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (tree_id, by) = (tree.to_owned(), person.map(str::to_owned));
        let spawned = std::thread::Builder::new().name("armada-activity-count".into()).spawn(move || {
            let Some(eng) = me.upgrade() else { return };
            let counted = [all.then_some(None), theirs.then_some(by.as_deref())].into_iter().flatten().try_for_each(|by| eng.db.count_activity_older(&tree_id, by, floor));
            eng.db.older_counted(&tree_id, by.as_deref());
            match counted {
                Ok(()) => eng.broadcast(ServerPush::ActivityRead { read: 1, of: 1 }),
                Err(e) => tracing::warn!("counting {tree_id}'s older Activity: {e}"),
            }
        });
        if spawned.is_err() {
            self.db.older_counted(tree, person);
        }
        Ok(None)
    }

    /// What a search of `tree`'s Activity finds ([`Request::ActivitySearch`]): in the whole
    /// history it keeps, by each event's kind, time and marks and, where it asks for words or
    /// who, by the words stored with it ([`crate::db::Db::activity_find_step`],
    /// a step of [`FIND_STEP`] events at a time, its connection given back between), then the rows a
    /// list makes of no one event of its own (a pin's run of changes, an agent waiting),
    /// said and matched alike; kept as a list keeps them (`rows_seen_by`, `asked`'s kinds and
    /// archived), newest first, at most [`FIND_MOST`]. Whether more matched.
    #[allow(clippy::too_many_arguments)]
    fn find_rows(
        &self,
        who: &Who,
        caller: &CallerContext,
        tree: &str,
        marks_of: &str,
        marked: bool,
        find: &ActivityFind,
        asked: &Asked<'_>,
        listed: &[Row],
        now: &Now,
        jobs_archived: &mut Option<HashSet<String>>,
        events: &mut HashMap<u64, ArmadaEvent>,
    ) -> Result<(Vec<Row>, bool), crate::db::DbError> {
        let seen = |r: &Row| !olo_armada_proto::activity::is_new(r.seen, r.archived, asked.fresh.contains(&r.seq));
        let kept = |r: &Row| r.archived == asked.archived && r.is_of(asked.kinds) && find.matches_seen(seen(r));
        // (A person's messages and the replies to them are among what people did.)
        let mut acts: Vec<&str> = asked.kinds.iter().filter_map(|k| act_of_kind(*k)).collect();
        acts.dedup();
        let mut within = Vec::new();
        // (Asked for kinds none of which is an event's: nothing of history.)
        if asked.kinds.is_empty() || !acts.is_empty() {
            within.push(FindIn::Listed);
        }
        if asked.kinds.contains(&ActivityKind::Message) {
            within.push(FindIn::AgentsMessages);
        }
        let mut found: Vec<Row> = Vec::new();
        for within in within {
            let acts = if within == FindIn::Listed { acts.as_slice() } else { &[] };
            let mut out: Vec<Row> = Vec::new();
            let mut keys: HashSet<(String, String)> = HashSet::new();
            let mut below = u64::MAX;
            loop {
                let (step, next) = self.db.activity_find_step(tree, marks_of, find, acts, within, asked.archived, below, FIND_STEP)?;
                let mut got = Vec::with_capacity(step.len());
                for r in step {
                    take(&mut got, &mut keys, r);
                }
                self.rows_seen_by(who, caller, tree, &now.agents, marked, jobs_archived, &mut got)?;
                out.extend(got.into_iter().filter(|r| kept(r)));
                match next {
                    Some(next) if out.len() <= FIND_MOST => below = next,
                    _ => break,
                }
            }
            found.append(&mut out);
        }
        let mut out = found;
        // (A pin's run and an agent waiting, as the list has them: said to be matched.)
        let made: Vec<&Row> = listed.iter().filter(|r| !matches!(r.of, Of::Event) && kept(r)).collect();
        if !made.is_empty() {
            let unread: Vec<u64> = seqs_of(made.iter().copied()).into_iter().filter(|s| !events.contains_key(s)).collect();
            events.extend(self.db.events_by_seqs(tree, &unread)?.into_iter().map(|ev| self.seen_as(who, ev)));
            for r in made {
                let Some(item) = item_of(r, events, now, false) else { continue };
                let said_who = item.by.as_deref().or(item.person.as_deref()).unwrap_or_default().to_lowercase();
                let words = olo_armada_proto::activity::search_words([item.line.as_str(), said_who.as_str()]);
                if find.matches(&words, &said_who, item.at_ms, seen(r)) {
                    out.push(Row {
                        seq: r.seq,
                        kind: r.kind,
                        by: r.by.clone(),
                        key: r.key.clone(),
                        seen: r.seen,
                        archived: r.archived,
                        kept_unread: r.kept_unread,
                        looked: r.looked,
                        counted_to: r.counted_to,
                        message: r.message.clone(),
                        of: r.of.clone(),
                    });
                }
            }
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.seq));
        out.dedup_by_key(|r| r.seq);
        let capped = out.len() > FIND_MOST;
        out.truncate(FIND_MOST);
        Ok((out, capped))
    }

    /// The `page`'s and the `news`' rows said, from their events (those not read already in
    /// `events`, read whole now), their files, who answered what they ask, and what tells
    /// whether an agent's stall still stands; `now` given what they need of it. A turn's end
    /// told again is no news to an app that had heard of the one it tells again
    /// (`news_after`).
    #[allow(clippy::too_many_arguments)]
    fn say_items(
        &self,
        who: &Who,
        tree: &str,
        marks_of: &str,
        marked: bool,
        now: &mut Now,
        events: &mut HashMap<u64, ArmadaEvent>,
        page: &[&Row],
        news: &[&Row],
        news_after: Option<u64>,
    ) -> Result<(Vec<ActivityItem>, Vec<ActivityItem>), crate::db::DbError> {
        // The page's own: its events read whole (those not read to sort it), its files', and
        // said.
        let seqs: Vec<u64> = seqs_of(page.iter().chain(news.iter()).copied()).into_iter().filter(|s| !events.contains_key(s)).collect();
        if !seqs.is_empty() {
            events.extend(self.db.events_by_seqs(tree, &seqs)?.into_iter().map(|ev| self.seen_as(who, ev)));
        }
        let mut files = HashMap::new();
        for ev in page.iter().chain(news.iter()).filter(|r| r.kind == ActivityKind::File).filter_map(|r| events.get(&r.seq)) {
            if let Some(id) = ev.payload.get("item_id").and_then(|v| v.as_str()).filter(|id| now.file_ids.contains(*id))
                && let Some(d) = self.db.get_delivery(tree, id)?
            {
                files.insert(id.to_owned(), d);
            }
        }
        // (A turn's end told again (`corrects`) is no news to an app that had heard of the one
        // it tells again: one turn's end, one note. Its row has the later's words, and the
        // earlier's marks, `Db::write_event`.)
        let told_before = |r: &&Row| matches!(r.of, Of::Waiting) && events.get(&r.seq).and_then(|e| e.payload.get("corrects")?.as_u64()).is_some_and(|c| news_after.is_some_and(|after| c <= after));
        let news: Vec<&Row> = news.iter().copied().filter(|r| !told_before(r)).collect();
        // (Who answered what the page's Wants You items asked, where a person did: the newest
        // People event about each, read by its own index.)
        let asked_of: Vec<&str> = page.iter().chain(news.iter()).filter(|r| r.kind == ActivityKind::WantsYou).filter_map(|r| r.key.as_deref()).collect();
        let answered = self.db.activity_by_keys(tree, marks_of, act::PEOPLE, &asked_of)?;
        let answer_seqs: Vec<u64> = answered.iter().map(|r| r.seq).collect();
        let answers: HashMap<String, (u64, PersonNamed)> = self
            .db
            .events_by_seqs(tree, &answer_seqs)?
            .into_iter()
            .filter_map(|ev| {
                let key = answered.iter().find(|r| r.seq == ev.seq)?.key.clone();
                Some((key, (ev.seq, person_named(&ev)?)))
            })
            .collect();
        (now.files, now.answers) = (files, answers);
        // (For any unled unknown-screen stall on this page or its news, read the live and durable
        // evidence needed to tell whether the stall still stands or the agent has moved past it:
        // zero extra queries on pages with none.)
        let mut stall_msg_ids: Vec<String> = Vec::new();
        let mut stall_agent_ids: Vec<String> = Vec::new();
        let mut stall_handles: Vec<String> = Vec::new();
        for ev in page.iter().chain(news.iter()).filter(|r| r.kind == ActivityKind::Agent).filter_map(|r| events.get(&r.seq)) {
            if ev.kind == EventKind::DaemonNotice
                && ev.payload.get("unknown_screen_hold").and_then(|v| v.as_bool()) == Some(true)
                && ev.payload.get("no_lead").and_then(|v| v.as_bool()) == Some(true)
            {
                if let Some(arr) = ev.payload.get("msg_ids").and_then(|v| v.as_array()) {
                    stall_msg_ids.extend(arr.iter().filter_map(|v| v.as_str().map(str::to_owned)));
                }
                if let Some(handle) = ev.handle.as_deref() {
                    if !stall_handles.iter().any(|h| h == handle) {
                        stall_handles.push(handle.to_owned());
                    }
                    if let Some(aid) = ev.agent_id.as_deref().or_else(|| now.agents.get(handle).map(|a| a.agent_id.as_str()))
                        && !stall_agent_ids.iter().any(|id| id == aid)
                    {
                        stall_agent_ids.push(aid.to_owned());
                    }
                }
            }
        }
        if !stall_msg_ids.is_empty() {
            stall_msg_ids.sort();
            stall_msg_ids.dedup();
            now.kept_msg_ids = self.db.undelivered_inbox_ids(&stall_msg_ids)?;
        }
        if !stall_agent_ids.is_empty() {
            now.moved_seq = self.db.latest_agent_move_seqs(&stall_agent_ids)?;
        }
        if !stall_handles.is_empty() {
            {
                let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
                for handle in &stall_handles {
                    if let Some(marks) = runs.get(&(tree.to_owned(), handle.clone()))
                        && marks.unknown_screen_cleared_seq > 0
                    {
                        now.stall_cleared_seq.insert(handle.clone(), marks.unknown_screen_cleared_seq);
                    }
                }
            }
            for handle in &stall_handles {
                if let Some(sess) = self.ptys.get(tree, handle)
                    && let Ok(stored) = self.db.get_agent(tree, handle)
                    && let Some(agent) = crate::harness::screen_agent(stored.manifest.cli)
                    && olo_agent_screen::at_prompt(agent, &sess.active_bottom_text(u16::MAX))
                {
                    now.at_prompt.insert(handle.clone());
                }
            }
        }
        let now = &*now;
        let events = &*events;
        let said = |r: &Row| {
            let mut item = item_of(r, events, now, marked)?;
            // Only the rows a person will receive, after access checks, sorting and paging.
            if marked && item.kind == ActivityKind::People && item.wording.is_none() {
                item.wording = people_words(events.get(&r.seq)?, &item.line).map(Box::new);
            }
            Some(item)
        };
        Ok((page.iter().filter_map(|r| said(r)).collect(), news.iter().filter_map(|r| said(r)).collect()))
    }

    /// Items `seqs` of `tree`'s Activity whole, for `who` ([`Request::ActivityShow`], what a
    /// reference copied from Activity ends with): each said as a list says it however far
    /// back it is (a pin's change as its run where it is the newest of it, with what is
    /// counted on it or was till it was written; a turn's end as its agent waiting where it
    /// still is), held to the list's rules of who sees what, with
    /// its detail. Those it can't show, gone or not the asker's to see, are said missing
    /// alike.
    fn activity_show(&self, who: &Who, caller: &CallerContext, tree: &str, seqs: &[u64]) -> Result<ActivityShowing, (String, String)> {
        let dbe = |e: crate::db::DbError| e.refusal();
        if seqs.len() > SHOW_MOST {
            return Err(("too_many".into(), format!("at most {SHOW_MOST} items are shown at once: {} were given", seqs.len())));
        }
        if self.db.activity_filling().is_some() {
            return Err(("reading".into(), "the host is reading its history for Activity, once after an update: ask again in a moment".into()));
        }
        let person = matches!(who, Who::Person).then(|| self.person_of(caller));
        let marks_of = person.as_deref().unwrap_or("\u{0}");
        let marked = person.is_some();
        let agents: HashMap<String, AgentNow> = self.db.agents_now(tree).map_err(dbe)?.into_iter().map(|a| (a.handle.clone(), a)).collect();
        let lead = matches!(who, Who::Agent(_)).then(|| self.tree_owner(tree)).flatten();
        let pins = self.db.pin_names(tree).map_err(dbe)?;
        let mut asked: Vec<u64> = seqs.to_vec();
        asked.sort_unstable();
        asked.dedup();
        let mut rows: Vec<Row> = Vec::new();
        let mut answer = marked.then(|| self.begin_answer());
        for &seq in &asked {
            let Some(r) = self.db.activity_row(tree, marks_of, seq).map_err(dbe)? else { continue };
            match r.act.as_str() {
                // (A pin's change: its run as the list says it, where it is the newest of
                // the pin's, or as the list said it while those made next were counted on it;
                // else, or where that is of what the asker may not see, this change alone.)
                act::PIN_CHANGED => {
                    let name = r.key.clone();
                    let event = |seq: u64| self.db.events_by_seqs(tree, &[seq]).map(|mut evs| evs.pop()).map_err(dbe);
                    let run = self.pin_run_shown(tree, marks_of, &name, seq, pins.contains(&name), answer.as_mut()).map_err(dbe)?;
                    let run = run.map(|(run, counted)| pin_row(&name, run, counted.as_ref(), marked)).filter(|run| sees(who, caller, lead.as_deref(), &agents, run.kind, run.by.as_deref()));
                    rows.push(match run {
                        Some(run) if run.seq == seq => run,
                        // (Of the row asked for still, whose newest change is the later event.)
                        Some(mut run) => {
                            if let Of::Run { last: last @ None, .. } = &mut run.of {
                                *last = event(run.seq)?.as_ref().map(Latest::of);
                            }
                            Row { seq, ..run }
                        }
                        // (Changes written as one event are said as it was written.)
                        None => {
                            let ev = event(seq)?;
                            let said = |key: &str| ev.as_ref().and_then(|ev| ev.payload.get(key));
                            let count = said("count").and_then(|v| v.as_u64()).unwrap_or(1).max(1);
                            let alone = ev.as_ref().map(actor).filter(|_| said("by_others_too").and_then(|v| v.as_bool()) != Some(true));
                            let of = Of::Run { count, since: seq, pending_ms: None, alone, person: None, last: None };
                            Row {
                                seq,
                                kind: ActivityKind::Pin,
                                by: r.handle,
                                key: Some(name),
                                seen: r.seen,
                                archived: r.archived,
                                kept_unread: r.kept_unread,
                                looked: r.looked,
                                counted_to: None,
                                message: None,
                                of,
                            }
                        }
                    });
                }
                // (A turn's end: its agent waiting for the person, where it still is and this
                // is its newest; else as its event put it.)
                act::IDLE => {
                    let handle = r.handle.clone().unwrap_or_default();
                    let waits = agents.get(&handle).is_some_and(waits_for_person)
                        && self.db.activity_by_keys(tree, marks_of, act::IDLE, &[handle.as_str()]).map_err(dbe)?.first().is_some_and(|newest| newest.seq == seq);
                    let of = if waits { Of::Waiting } else { Of::Event };
                    rows.push(Row {
                        seq,
                        kind: ActivityKind::Agent,
                        by: r.handle,
                        key: None,
                        seen: r.seen,
                        archived: r.archived,
                        kept_unread: r.kept_unread,
                        looked: r.looked,
                        counted_to: None,
                        message: None,
                        of,
                    });
                }
                _ => take(&mut rows, &mut HashSet::new(), r),
            }
        }
        let mut jobs_archived = None;
        self.rows_seen_by(who, caller, tree, &agents, marked, &mut jobs_archived, &mut rows).map_err(dbe)?;
        let file_ids = self.db.delivery_ids_of(tree).map_err(dbe)?;
        let decisions = self.db.decision_ids(tree).map_err(dbe)?;
        let pin_asks = self.db.pin_asks(tree).map_err(dbe)?;
        let mut now = self.tree_now(tree, agents, file_ids, pins, pin_asks, decisions);
        let mut events = HashMap::new();
        let page: Vec<&Row> = rows.iter().collect();
        let (said, _) = self.say_items(who, tree, marks_of, marked, &mut now, &mut events, &page, &[], None).map_err(dbe)?;
        let mut items = Vec::with_capacity(said.len());
        for item in said {
            let detail = self.activity_detail(who, caller, tree, item.seq).ok().filter(|d| *d != ActivityDetail::default());
            // (The files a person's message carried, where the agent asking is the one whose
            // own folder they are in: told where.)
            let files_in = match who {
                Who::Agent(me)
                    if detail.as_ref().is_some_and(|d| d.notes.iter().any(|n| matches!(n, DetailNote::AttachedFiles { .. })))
                        && events.get(&item.seq).and_then(|ev| ev.handle.as_deref()) == Some(me.manifest.handle.as_str()) =>
                {
                    super::files::agent_files_dir(self, &me.agent_id).map(|dir| dir.display().to_string())
                }
                _ => None,
            };
            items.push(ActivityShown { item, detail, files_in });
        }
        if let Some(answer) = answer {
            answer.given(items.iter().map(|i| i.item.seq));
        }
        let shown: HashSet<u64> = items.iter().map(|i| i.item.seq).collect();
        let missing = seqs.iter().copied().filter(|s| !shown.contains(s)).collect();
        Ok(ActivityShowing { items, missing })
    }

    /// Full preview detail for one Activity item (`seq` of `tree`): what the list row leaves
    /// out (the whole words of an approval, question, decision, person's action or agent
    /// event, and what was answered). Held to the same visibility rules as [`Self::activity_page`].
    fn activity_detail(&self, who: &Who, caller: &CallerContext, tree: &str, seq: u64) -> Result<ActivityDetail, (String, String)> {
        let dbe = |e: crate::db::DbError| e.refusal();
        let Some(ev) = self.db.events_by_seqs(tree, &[seq]).map_err(dbe)?.into_iter().next() else {
            return Err(("not_found".into(), format!("no activity item `{seq}` in `{tree}`")));
        };
        let act_info = olo_armada_proto::activity::activity_of(ev.kind, ev.handle.as_deref(), &ev.payload);
        if act_info.is_none() || ev.kind == EventKind::AgentExited && self.db.was_terminal_exit(tree, seq).map_err(dbe)? {
            return Err(("not_found".into(), format!("event `{seq}` is not an activity item of `{tree}`")));
        }
        let is_people = matches!(act_info, Some((act::PEOPLE, _)));
        let is_message = matches!(act_info, Some((act::MESSAGE, _))) || ev.kind == EventKind::MessageReplied;
        let has_thread = is_message || (is_people && olo_armada_proto::activity::says_message(ev.kind, &ev.payload));
        if (is_message && !reaches(caller, ActivityKind::Message)) || (is_people && !reaches(caller, ActivityKind::People)) {
            return Err(("not_found".into(), format!("no activity item `{seq}` in `{tree}`")));
        }
        if let Who::Agent(me) = who
            && self.tree_owner(tree).as_deref() != Some(me.manifest.handle.as_str())
        {
            let agents: HashMap<String, AgentNow> = self.db.agents_now(tree).map_err(dbe)?.into_iter().map(|a| (a.handle.clone(), a)).collect();
            let mine = &me.manifest.handle;
            let may = if has_thread {
                let ends = self.db.message_ends(&[seq]).map_err(dbe)?;
                ends.get(&seq).is_some_and(|ends| super::replies::may_read_below(me, &agents).message(ends))
            } else {
                let visible = ev.handle.as_deref().is_some_and(|h| !h.starts_with('@') && (h == mine || is_below(&agents, h, mine)));
                if visible && (matches!(act_info, Some((act::FILE | act::JOB | act::PIN | act::PIN_CHANGED, _))) || ev.kind == EventKind::PinAsked) {
                    let writers = self.db.activity_writers(tree, &[seq]).map_err(dbe)?;
                    written_below(who, &super::replies::may_read_below(me, &agents), ev.handle.as_deref(), writers.get(&seq))
                } else {
                    visible
                }
            };
            if !may {
                return Err(("forbidden".into(), format!("`{mine}` may read only its own activity and that of agents below it")));
            }
        }
        let (_, ev) = self.seen_as(who, ev);

        // Look up the newest People event about `key` written after `ev.seq`.
        let person_answer = |key: &str| -> Result<Option<ArmadaEvent>, (String, String)> {
            let rows = self.db.activity_by_keys(tree, "\u{0}", act::PEOPLE, &[key]).map_err(dbe)?;
            let Some(row) = rows.into_iter().find(|r| r.seq > ev.seq) else { return Ok(None) };
            Ok(self.db.events_by_seqs(tree, &[row.seq]).map_err(dbe)?.into_iter().next())
        };
        let fill_person = |detail: &mut ActivityDetail, res: &ArmadaEvent| {
            detail.answered_at_ms = Some(res.ts);
            if let Some(p) = person_named(res) {
                detail.answered_by = Some(DetailAnsweredBy::Person { name: p.name, known_by: p.known_by });
            }
        };

        let mut detail = ActivityDetail::default();
        // (A message's whole conversation, what of it is new to the person said.)
        let message = text(&ev, "msg_id");
        if has_thread {
            let person = matches!(who, Who::Person).then(|| self.person_of(caller));
            (detail.thread, detail.thread_of) = self.conversation_of(tree, &message, person.as_deref()).map_err(dbe)?;
        }
        if is_message {
            detail.body = detail.thread.iter().find(|m| m.id == message).map_or_else(|| text(&ev, "text"), |m| m.text.clone());
            return Ok(detail);
        }
        if is_people {
            self.fill_people_detail(tree, &ev, &mut detail).map_err(dbe)?;
            return Ok(detail);
        }
        match ev.kind {
            EventKind::ApprovalNeeded => {
                if let Ok(AgentState::WaitingApproval(b)) = serde_json::from_value::<AgentState>(ev.payload.clone()) {
                    detail.tool = b.tool.as_deref().map(|t| if t == olo_armada_proto::FOLDER_TRUST_TOOL { DetailTool::FolderTrust } else { DetailTool::Named { name: t.to_owned() } });
                    detail.body = if !b.summary.trim().is_empty() {
                        b.summary.clone()
                    } else if !b.raw_box.trim().is_empty() {
                        b.raw_box.clone()
                    } else {
                        String::new()
                    };
                    detail.command = b.command.clone().filter(|c| !c.trim().is_empty());
                    detail.choices = b.choices.iter().map(|c| format!("{}. {}", c.index, c.label)).collect();
                    if b.unread {
                        detail.notes.push(DetailNote::BoxTaller);
                    }
                    if b.words_from == "hook_silent" {
                        detail.notes.push(DetailNote::ReadFromScreen);
                    }
                    let resolved = match person_answer(&b.approval_id)? {
                        Some(res) => Some(res),
                        None => self.db.approval_resolution(tree, ev.agent_id.as_deref(), ev.seq, &b.approval_id).map_err(dbe)?,
                    };
                    if let Some(res) = resolved {
                        fill_person(&mut detail, &res);
                        if detail.answered_by.is_none() {
                            detail.answered_by = match res.payload.get("by").and_then(|v| v.as_str()) {
                                Some("auto_approve") => Some(DetailAnsweredBy::AutoApprove),
                                Some("policy_rule") => Some(DetailAnsweredBy::AllowRule),
                                Some(other) if !other.is_empty() => Some(DetailAnsweredBy::Agent { handle: other.to_owned() }),
                                _ => None,
                            };
                        }
                        let choice_idx = res.payload.get("choice").and_then(|v| v.as_u64()).map(|n| n as usize);
                        let label = text(&res, "label");
                        let text_answer = |s: String| match s.as_str() {
                            "Yes" => DetailAnswer::Yes,
                            "No" => DetailAnswer::No,
                            _ => DetailAnswer::Text { text: s },
                        };
                        detail.answer = if !label.is_empty() {
                            Some(text_answer(label))
                        } else if let Some(found) = choice_idx.and_then(|idx| b.choices.iter().find(|c| c.index == idx).map(|c| c.label.clone())) {
                            Some(text_answer(found))
                        } else {
                            match (res.payload.get("answer").and_then(|v| v.as_str()), choice_idx) {
                                (Some("yes"), _) => Some(DetailAnswer::Yes),
                                (Some("no"), _) => Some(DetailAnswer::No),
                                (Some(other), _) if !other.is_empty() => Some(DetailAnswer::Text { text: other.to_owned() }),
                                (_, Some(idx)) => Some(DetailAnswer::Choice { index: idx }),
                                _ => None,
                            }
                        };
                    }
                }
            }
            EventKind::QuestionNeeded => {
                if let Ok(AgentState::WaitingQuestion(q) | AgentState::QueuedQuestion(q)) = serde_json::from_value::<AgentState>(ev.payload.clone()) {
                    detail.body = q.prompt;
                    detail.choices = q.options;
                    if let Some(res) = person_answer(&q.question_id)? {
                        fill_person(&mut detail, &res);
                        let ans = text(&res, "answer");
                        if !ans.is_empty() {
                            detail.answer = Some(DetailAnswer::Text { text: ans });
                        }
                    }
                }
            }
            EventKind::DecisionAsked => {
                detail.body = text(&ev, "text");
                let entry_id = text(&ev, "entry_id");
                if !entry_id.is_empty()
                    && let Some(res) = person_answer(&entry_id)?
                {
                    fill_person(&mut detail, &res);
                    let removed = res.payload.get("removed").and_then(|v| v.as_bool()) == Some(true);
                    let section = text(&res, "section");
                    detail.answer = if removed { Some(DetailAnswer::Dismissed) } else { parse_board_section(&section).map(|section| DetailAnswer::MovedTo { section }) };
                }
            }
            EventKind::PinAsked => {
                detail.body = text(&ev, "why");
                let ask_id = text(&ev, "ask_id");
                if !ask_id.is_empty()
                    && let Some(res) = person_answer(&format!("pin-ask:{ask_id}"))?
                {
                    fill_person(&mut detail, &res);
                    let action = text(&res, "action");
                    detail.answer = Some(if !action.is_empty() { DetailAnswer::PinPressed { action } } else { DetailAnswer::GotIt });
                }
            }
            EventKind::DaemonNotice if ev.payload.get("conversation_to_choose").and_then(|v| v.as_bool()) == Some(true) => {
                if let Some(handle) = ev.handle.as_deref()
                    && let Some(res) = person_answer(&format!("conversation:{handle}"))?
                {
                    fill_person(&mut detail, &res);
                    let to = text(&res, "to");
                    detail.answer = Some(if !to.is_empty() { DetailAnswer::ResumedConversation { conversation: to } } else { DetailAnswer::NewConversation });
                }
            }
            EventKind::DaemonNotice
                if ev.payload.get("unknown_screen_hold").and_then(|v| v.as_bool()) == Some(true)
                    && ev.payload.get("no_lead").and_then(|v| v.as_bool()) == Some(true) =>
            {
                let kept = ev.payload.get("messages_kept").and_then(|v| v.as_u64()).unwrap_or(1);
                let raw_tail = text(&ev, "screen_tail");
                let screen_blank = raw_tail == "(screen is blank)";
                detail.unknown_screen = Some(DetailUnknownScreen {
                    handle: ev.handle.clone().unwrap_or_default(),
                    kept,
                    screen_tail: if screen_blank { String::new() } else { raw_tail },
                    screen_blank,
                    first_words: text(&ev, "first_words"),
                });
            }
            EventKind::DaemonNotice if ev.payload.get("codex_filter_handover").and_then(|v| v.as_str()).is_some() => {
                detail.body = text(&ev, "detail");
            }
            EventKind::AgentIdle => {
                // (Its own words; where it was written before they came, the agent's last ones
                // while they are that turn's: it is at rest since, this its newest turn's end.)
                let msg = ev.last_message.clone().filter(|m| !m.trim().is_empty()).or_else(|| {
                    let handle = ev.handle.as_deref()?;
                    let newest = self.db.activity_by_keys(tree, "\u{0}", act::IDLE, &[handle]).ok()?;
                    let agent = self.db.agents_now(tree).ok()?.into_iter().find(|a| a.handle == handle && ev.agent_id.as_deref() == Some(a.agent_id.as_str()))?;
                    agent.last_message.filter(|_| matches!(agent.state, AgentState::Idle) && newest.first().is_some_and(|r| r.seq == seq))
                });
                detail.body = msg.unwrap_or_default();
            }
            EventKind::AgentExited => {
                detail.body = ev.last_message.clone().filter(|m| !m.trim().is_empty()).unwrap_or_default();
                if let Some(code) = ev.payload.get("code").and_then(|v| v.as_i64()) {
                    detail.notes.push(DetailNote::ExitCode { code });
                } else if ev.payload.get("reconciled_on_startup").and_then(|v| v.as_bool()) == Some(true) {
                    detail.notes.push(DetailNote::LostOnRestart);
                }
            }
            EventKind::StateChanged => {
                detail.body = text(&ev, "detail");
                let provider = text(&ev, "provider");
                if !provider.is_empty() {
                    detail.notes.push(DetailNote::Provider { provider });
                }
            }
            EventKind::CutOff => {
                detail.body = text(&ev, "why");
            }
            EventKind::PinSourceSet => {
                let words: Vec<String> = ev.payload.get("command").and_then(|c| c.as_array()).map(|c| c.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()).unwrap_or_default();
                if !words.is_empty() {
                    detail.command = Some(words.join(" "));
                }
                let cwd = text(&ev, "cwd");
                if !cwd.is_empty() {
                    detail.notes.push(DetailNote::Folder { path: cwd });
                }
                if let Some(every) = ev.payload.get("every_secs").and_then(|v| v.as_u64())
                    && every > 0
                {
                    detail.notes.push(DetailNote::RunsEvery { secs: every });
                }
            }
            _ => {}
        }
        Ok(detail)
    }

    /// Populate [`ActivityDetail`] for a [`ActivityKind::People`] event with its full verbatim
    /// words and typed secondary facts (never host-made sentences).
    fn fill_people_detail(&self, tree: &str, ev: &ArmadaEvent, detail: &mut ActivityDetail) -> Result<(), crate::db::DbError> {
        let flag = |key: &str| ev.payload.get(key).and_then(|v| v.as_bool()) == Some(true);
        match ev.kind {
            EventKind::PeerMessage if ev.payload.get("pin").is_some() => {
                let pin_name = text(ev, "pin");
                let title = text(ev, "title");
                let action = text(ev, "action");
                let msg_id = text(ev, "msg_id");
                let inbox = if !msg_id.is_empty() { self.db.list_inbox_ids(&[msg_id])?.into_iter().find(|i| i.tree_id == tree) } else { None };
                let fields = inbox.as_ref().map(|item| parse_pin_press_fields(&item.body, &pin_name, &title, &action)).unwrap_or_default();
                detail.pin_press = Some(DetailPinPress { title, action, fields });
                if let Some(n) = ev.payload.get("files").and_then(|v| v.as_u64())
                    && n > 0
                {
                    detail.notes.push(DetailNote::FilesAttached { count: n });
                }
                if let Some(handle) = ev.handle.as_deref() {
                    detail.notes.push(DetailNote::Agent { handle: handle.to_owned() });
                }
            }
            EventKind::PeerMessage => {
                let msg_id = text(ev, "msg_id");
                let inbox = if !msg_id.is_empty() { self.db.list_inbox_ids(&[msg_id])?.into_iter().find(|i| i.tree_id == tree) } else { None };
                if let Some(item) = inbox {
                    detail.body = item.body;
                    if !item.files.is_empty() {
                        let files = item.files.iter().map(|f| DetailAttachedFile { name: f.path.rsplit('/').next().unwrap_or(&f.path).to_owned(), size: f.size }).collect();
                        detail.notes.push(DetailNote::AttachedFiles { files });
                    }
                } else {
                    detail.body = ev
                        .last_message
                        .clone()
                        .filter(|m| !m.is_empty())
                        .or_else(|| {
                            let t = text(ev, "text");
                            (!t.is_empty()).then_some(t)
                        })
                        .unwrap_or_default();
                }
                if let Some(handle) = ev.handle.as_deref() {
                    detail.notes.push(DetailNote::ToAgent { handle: handle.to_owned() });
                }
                if flag("as_command") {
                    detail.notes.push(DetailNote::SentAsCommand);
                }
            }
            EventKind::BoardUpdated => {
                detail.body = text(ev, "text");
                if let Some(section) = parse_board_section(&text(ev, "section")) {
                    if flag("removed") {
                        detail.notes.push(DetailNote::RemovedFromSection { section });
                    } else {
                        detail.notes.push(DetailNote::BoardSection { section });
                    }
                }
                let owner = text(ev, "owner");
                if !owner.is_empty() {
                    detail.notes.push(DetailNote::Owner { owner });
                }
            }
            EventKind::ApprovalResolved => {
                detail.body = text(ev, "label");
                if let Some(handle) = ev.handle.as_deref() {
                    detail.notes.push(DetailNote::Agent { handle: handle.to_owned() });
                }
            }
            EventKind::PersonActed => {
                let did = text(ev, "did");
                if matches!(did.as_str(), "reminder_add" | "reminder_edit" | "reminder_remove" | "reminder_given") {
                    let item_id = text(ev, "item_id");
                    let inbox = if !item_id.is_empty() { self.db.list_inbox_ids(&[item_id])?.into_iter().find(|i| i.tree_id == tree) } else { None };
                    if let Some(item) = inbox {
                        detail.body = item.body;
                        if let Some(handle) = ev.handle.as_deref() {
                            detail.notes.push(DetailNote::Agent { handle: handle.to_owned() });
                        }
                    }
                } else if did == "answered" {
                    let ans = text(ev, "answer");
                    if !ans.is_empty() {
                        detail.body = ans;
                        if let Some(handle) = ev.handle.as_deref() {
                            detail.notes.push(DetailNote::Agent { handle: handle.to_owned() });
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Parse a board section stored in an event payload (`BoardSection::label()` or key).
fn parse_board_section(s: &str) -> Option<olo_armada_proto::BoardSection> {
    use olo_armada_proto::BoardSection;
    BoardSection::parse(s).or_else(|| match s.trim().to_ascii_lowercase().as_str() {
        "blocked on" => Some(BoardSection::BlockedOn),
        "decisions for owner" => Some(BoardSection::DecisionsForOwner),
        "up next" => Some(BoardSection::Next),
        _ => None,
    })
}

/// Extract typed pin-press field values from the owner's inbox message (never duplicated into
/// the `peer_message` event payload). Uses streaming JSON decoding after the exact `PinAction`
/// prefix so field values containing braces or daemon prose still parse cleanly.
fn parse_pin_press_fields(body: &str, pin_name: &str, title: &str, action: &str) -> Vec<(String, String)> {
    let head = format!("{}{}” ({pin_name}): “{action}” was pressed.", crate::db::PIN_PRESS_PREFIX, title);
    let Some(after) = body.strip_prefix(&head).and_then(|rest| rest.strip_prefix(" Its fields: ")) else {
        return Vec::new();
    };
    let mut stream = serde_json::Deserializer::from_str(after).into_iter::<serde_json::Value>();
    let Some(Ok(serde_json::Value::Object(obj))) = stream.next() else {
        return Vec::new();
    };
    obj.into_iter().map(|(k, v)| (k, v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()))).collect()
}

/// The events rows `rows` are said from, each once: a row's own, and a run's first too.
fn seqs_of<'a>(rows: impl Iterator<Item = &'a Row>) -> Vec<u64> {
    let mut seqs: Vec<u64> = rows
        .flat_map(|r| match r.of {
            Of::Run { since, .. } => vec![r.seq, since],
            _ => vec![r.seq],
        })
        .collect();
    seqs.sort_unstable();
    seqs.dedup();
    seqs
}

/// The act a list's events of `kind` are written with ([`take`] the other way): none for
/// a kind no event is.
fn act_of_kind(kind: ActivityKind) -> Option<&'static str> {
    Some(match kind {
        ActivityKind::File => act::FILE,
        ActivityKind::Pin => act::PIN,
        ActivityKind::WantsYou => act::WANTS,
        ActivityKind::Agent => act::AGENT,
        ActivityKind::Job => act::JOB,
        ActivityKind::People | ActivityKind::Message => act::PEOPLE,
        #[allow(unreachable_patterns)]
        _ => return None,
    })
}

/// Whether agent `a` is a top-level one waiting for its person: listed as one item while
/// it does, its newest turn's end.
fn waits_for_person(a: &AgentNow) -> bool {
    a.parent.is_none() && matches!(a.state, AgentState::Idle) && a.wait_state == WaitState::WaitingForLead
}

/// Pin `name`'s run of changes as a list has it: new while any is unseen, its count of
/// those while there are any, of all of them otherwise; what is `counted`, not yet written,
/// on it too, and brings it back from what they archived where anyone else made any of it.
/// `marked`: said to a person (else counted whole, from where it began).
fn pin_row(name: &str, run: crate::db::PinRun, counted: Option<&Counting>, marked: bool) -> Row {
    let pending = counted.filter(|c| c.last_seq == Some(run.head.seq));
    let (mut count, mut since, mut seen) = if run.unseen > 0 { (run.unseen, run.unseen_from.unwrap_or(run.from), false) } else { (run.total, run.from, true) };
    let mut pending_ms = None;
    // (Who made all the changes the row counts, where one did: the run's from where it
    // counts them, the counted ones', or both where they agree.)
    let mut alone = run.by.clone().filter(|_| (if marked { since } else { run.from }) >= run.by_from);
    if let Some(c) = pending {
        let unseen = c.n - c.seen;
        match (seen, unseen) {
            // (Seen as it stood, what was counted with it too: no news.)
            (true, 0) => count += c.n,
            // (Seen before these came: they are the news.)
            (true, _) => (count, seen, pending_ms) = (unseen, false, Some(c.from_ms)),
            // (New before them: they are counted with what is, the person's own too.)
            (false, _) => count += c.n,
        }
        since = if pending_ms.is_some() { run.head.seq } else { since };
        alone = if pending_ms.is_some() || alone == c.alone { c.alone.clone() } else { None };
    }
    let seen = marked && seen;
    let count = if marked { count } else { run.total + pending.map_or(0, |p| p.n) };
    let since = if marked { since } else { run.from };
    let last = pending.map(|c| c.last.clone());
    let person = last.as_ref().map_or_else(|| run.by_person.clone(), |last| last.by.person.clone());
    // (Archived as it stood: anyone else's change since brings it back, counted as written.)
    let archived = run.head.archived && pending.is_none_or(|p| p.archived);
    let kept_unread = marked && !archived && (run.head.kept_unread || pending.is_some_and(|p| p.kept_unread));
    let looked = (run.head.looked || !run.head.kept_unread) && pending.is_none_or(|p| p.looked);
    Row {
        seq: run.head.seq,
        kind: ActivityKind::Pin,
        by: last.as_ref().map_or_else(|| run.head.handle.clone(), |last| last.by.handle.clone()),
        key: Some(name.to_owned()),
        seen,
        archived,
        kept_unread,
        looked,
        counted_to: marked.then(|| pending.map_or(run.to, |p| p.to).unwrap_or(0)),
        message: None,
        of: Of::Run { count, since, pending_ms, alone, person, last },
    }
}

/// What a search of Activity reads of listed event `ev` (`activity_text`), whose Activity
/// columns are `act` and `key`: written with it ([`crate::db::Db`]'s `write_event`), or for
/// an older database's events after the daemon answers. Who it is of, as the list's Who
/// column says it, and its words as [`olo_armada_proto::activity::search_words`] keeps them: the line a list says
/// for it as it was written (a file's with its size and note, from the file it `sent`
/// while that is on the host), its summary, what it names (a pin's title, an asking's
/// words, a message), and who. In English: the kinds a list says in other words are found
/// by the Show menu.
pub(crate) fn search_text(ev: &ArmadaEvent, act: &str, key: &str, sent: Option<&olo_armada_proto::files::Delivery>) -> (String, String) {
    // (A stall's screen and held message, which only its agent's lead may read, are no
    // words to find it by.)
    let hidden;
    let ev = if ev.kind == EventKind::DaemonNotice && ev.payload.get("unknown_screen_hold").and_then(|v| v.as_bool()) == Some(true) {
        let mut e = ev.clone();
        super::access::unknown_screen_hidden(&mut e);
        e.last_message = None;
        hidden = e;
        &hidden
    } else {
        ev
    };
    let mut rows = Vec::with_capacity(1);
    take(
        &mut rows,
        &mut HashSet::new(),
        ActRow { seq: ev.seq, ts: ev.ts, handle: ev.handle.clone(), act: act.to_owned(), key: key.to_owned(), seen: false, archived: false, kept_unread: false, looked: false, sender: None },
    );
    let events = HashMap::from([(ev.seq, ev.clone())]);
    let mut now = Now::default();
    if let Some(d) = sent {
        now.file_ids.insert(d.item_id.clone());
        now.files.insert(d.item_id.clone(), d.clone());
    }
    let item = rows.first().and_then(|r| item_of(r, &events, &now, false));
    // (Who as the list's Who column says it: an agent's handle, else the person's name.)
    let who = item.as_ref().and_then(|i| i.by.clone().or_else(|| i.person.clone())).unwrap_or_default();
    let line = item.map(|i| i.line).unwrap_or_default();
    let by = ev.handle.clone().filter(|h| !h.starts_with('@'));
    let person = person_named(ev).map(|p| p.name);
    let mut parts: Vec<String> = vec![line, ev.summary.clone()];
    for field in ["name", "title", "text", "question", "prompt", "summary", "command", "action", "reason", "why", "body"] {
        if let Some(v) = ev.payload.get(field).and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
            parts.push(v.to_owned());
        }
    }
    parts.extend(sent.map(|d| d.note.clone()).filter(|n| !n.is_empty()));
    parts.extend(ev.last_message.clone().filter(|m| !m.is_empty()));
    parts.extend(person);
    parts.extend(by);
    parts.push(who.clone());
    (who, olo_armada_proto::activity::search_words(parts.iter().map(String::as_str)))
}

/// Event row `r` taken into the list as an item: once for each approval or question (its
/// newest asking, the first met).
fn take(rows: &mut Vec<Row>, keys: &mut HashSet<(String, String)>, r: ActRow) {
    if !keys.insert((r.act.clone(), r.key.clone())) && r.act == act::WANTS {
        return;
    }
    let Some(kind) = kind_of_act(&r.act) else { return };
    let mut by = r.handle.filter(|h| !h.starts_with('@'));
    let message = match (r.act.as_str(), r.key.as_str()) {
        (act::PEOPLE, act::PERSONS_MESSAGE) => Some(Between::Asked),
        (act::PEOPLE, key) => key.strip_prefix(act::REPLY_TO).map(|to| Between::Answered { to: to.to_owned(), mine: false }),
        (act::MESSAGE, _) => {
            by = r.sender;
            Some(Between::Agents)
        }
        _ => None,
    };
    let kind = if matches!(message, Some(Between::Answered { .. })) { ActivityKind::Message } else { kind };
    // (What it asks, where it asks; the pin it is of, where it is one's; the job; host updates.)
    let key = (matches!(kind, ActivityKind::WantsYou | ActivityKind::Pin | ActivityKind::Job) || r.key.starts_with("host_update:")).then_some(r.key);
    rows.push(Row { seq: r.seq, kind, by, key, seen: r.seen, archived: r.archived, kept_unread: r.kept_unread, looked: r.looked, counted_to: None, message, of: Of::Event });
}

/// The kind of a listed event by its act ([`crate::db::LISTED`]); none for the rest.
fn kind_of_act(act: &str) -> Option<ActivityKind> {
    Some(match act {
        act::FILE => ActivityKind::File,
        act::PIN => ActivityKind::Pin,
        act::WANTS | crate::db::COUNT_PIN_ASK => ActivityKind::WantsYou,
        act::AGENT => ActivityKind::Agent,
        act::JOB => ActivityKind::Job,
        act::PEOPLE | crate::db::COUNT_WROTE => ActivityKind::People,
        act::MESSAGE | crate::db::COUNT_REPLIED => ActivityKind::Message,
        _ => return None,
    })
}

/// Whether whoever asks can be told of items of `kind`: none of what people did for an app
/// below the wire's level 3, which can't say it, nor of messages below its level 7.
fn reaches(caller: &CallerContext, kind: ActivityKind) -> bool {
    let wire = caller.wire.unwrap_or(0);
    match kind {
        ActivityKind::People => wire >= PEOPLE_ITEMS_WIRE,
        ActivityKind::Message => wire >= REPLIES_WIRE,
        _ => true,
    }
}

/// A known writer must belong to this agent's branch. A name alone
/// gives no evidence about the earlier agent's parent.
fn written_below(who: &Who, may: &MayRead, handle: Option<&str>, writer: Option<&String>) -> bool {
    match may {
        MayRead::All => true,
        MayRead::Of(ids) => writer.map_or_else(|| who.named_in_history(handle), |id| ids.contains(id)),
    }
}

/// Whether `who` may be shown an item of `kind` that is agent `by`'s and no message
/// ([`messages_read_by`]), in a tree whose lead is `lead`: for an agent not the lead, what it
/// and the agents below it did.
fn sees(who: &Who, caller: &CallerContext, lead: Option<&str>, agents: &HashMap<String, AgentNow>, kind: ActivityKind, by: Option<&str>) -> bool {
    reaches(caller, kind)
        && match who {
            Who::Agent(me) if lead != Some(me.manifest.handle.as_str()) => by.is_some_and(|by| by == me.manifest.handle || is_below(agents, by, &me.manifest.handle)),
            _ => true,
        }
}

/// Which messages of a tree whose lead is `lead` `who` may be shown.
fn messages_read_by(who: &Who, lead: Option<&str>, agents: &HashMap<String, AgentNow>) -> MayRead {
    match who {
        Who::Agent(me) if lead != Some(me.manifest.handle.as_str()) => super::replies::may_read_below(me, agents),
        _ => MayRead::All,
    }
}

/// Whether `handle` is below `ancestor` in the tree, by the agents' leads.
pub(super) fn is_below(agents: &HashMap<String, AgentNow>, handle: &str, ancestor: &str) -> bool {
    let mut at = handle;
    for _ in 0..64 {
        match agents.get(at).and_then(|a| a.parent.as_deref()) {
            Some(parent) if parent == ancestor => return true,
            Some(parent) => at = parent,
            None => return false,
        }
    }
    false
}

/// Row `r` said, from its events, as what it is about stands now. None only where its event
/// is gone (removed between the list's two reads): a row the list counts is always said, so
/// it can always be seen and marked.
fn item_of(r: &Row, events: &HashMap<u64, ArmadaEvent>, now: &Now, words: bool) -> Option<ActivityItem> {
    let ev = events.get(&r.seq)?;
    let item = said_now(r, ev, events, now, words).unwrap_or_else(|| as_it_stood(ev, r, now, words));
    Some(ActivityItem { seen: r.seen, archived: r.archived, counted_to: r.counted_to, kept_unread: r.kept_unread, ..item })
}

/// Row `r`, of event `ev`, said as what it is about stands now; None where `ev`'s payload
/// can't be read as today's types read it (a waiting agent's reads none).
fn said_now(r: &Row, ev: &ArmadaEvent, events: &HashMap<u64, ArmadaEvent>, now: &Now, words: bool) -> Option<ActivityItem> {
    let read = ev.payload.is_object();
    Some(match &r.of {
        Of::Waiting => {
            let handle = ev.handle.clone()?;
            let said = now.agents.get(&handle).and_then(|a| a.last_message.as_deref()).map(|m| crate::engine::hooks::one_line(m, 160)).filter(|m| !m.is_empty());
            let line = match &said {
                Some(said) => format!("{handle} is waiting for you: {said}"),
                None => format!("{handle} is waiting for you"),
            };
            let wording = words.then(|| Box::new(ActivityWording::Waiting { excerpt: said }));
            ActivityItem { line, wording, target: ActivityTarget::Agent { handle: handle.clone() }, by: Some(handle), ..base(ev, ActivityKind::Agent) }
        }
        Of::Run { count, since, pending_ms, alone, last, .. } if read => {
            let (count, since, pending_ms) = (*count, *since, *pending_ms);
            let name = text(ev, "name");
            let state = if now.pins.contains(&name) { ActivityState::Open } else { ActivityState::Removed };
            let since_ms = pending_ms.or_else(|| events.get(&since).and_then(|s| s.payload.get("first_ms").and_then(|v| v.as_i64()).filter(|f| *f > 0).or(Some(s.ts)))).unwrap_or(ev.ts);
            let count = count.min(u64::from(u32::MAX)) as u32;
            // (Where the newest change is not `ev`'s, the row is of it all the same.)
            let mut row = base(ev, ActivityKind::Pin);
            if let Some(Latest { by, .. }) = last {
                (row.by, row.person, row.known_by) = (by.handle.clone(), by.person.clone(), by.known);
            }
            let Latest { by, title, at_ms } = last.clone().unwrap_or_else(|| Latest::of(ev));
            let last = said_by(&by);
            let line = changed_line(alone.as_deref(), &last, &title, count);
            let wording = words.then(|| {
                let multiple = count > 1 && alone.is_none();
                let last = if count > 1 { alone.clone().unwrap_or(last) } else { last };
                Box::new(ActivityWording::PinChanged { title, last, multiple })
            });
            ActivityItem { line, wording, target: ActivityTarget::Pin { name }, state, count, since_ms, at_ms: at_ms.max(since_ms), ..row }
        }
        Of::Event if read => event_item(ev, now, words)?,
        Of::Run { .. } | Of::Event => return None,
    })
}

/// Row `r`, of event `ev` whose payload today's types can't read (an older build's, which
/// they have since gained fields over; or none at all), said as the event itself keeps it:
/// its summary, agent, time and kind, offering only its agent. How it stands now is said
/// where that can be told without today's type, as a readable one's is: an approval or a
/// question its agent no longer stands on (its id is one field) is answered, an agent's
/// stop is "running again" once it runs. The rest, and one its agent still stands on, is
/// "as it stood".
fn as_it_stood(ev: &ArmadaEvent, r: &Row, now: &Now, words: bool) -> ActivityItem {
    let item = base(ev, r.kind);
    let target = match item.by.clone() {
        Some(handle) => ActivityTarget::Agent { handle },
        None => ActivityTarget::Unknown,
    };
    let standing = item.by.as_deref().and_then(|h| now.agents.get(h)).map(|a| &a.state);
    let id = |key: &str| ev.payload.get(key).and_then(|v| v.as_str()).filter(|v| !v.is_empty());
    let state = match (r.kind, &r.of) {
        (ActivityKind::WantsYou, Of::Event) => {
            let still = match (id("approval_id"), id("question_id")) {
                (Some(a), _) => matches!(standing, Some(AgentState::WaitingApproval(s)) if s.approval_id == a),
                (None, Some(q)) => matches!(standing, Some(AgentState::WaitingQuestion(s) | AgentState::QueuedQuestion(s)) if s.question_id == q),
                (None, None) => true,
            };
            if still { ActivityState::AsItStood } else { ActivityState::Answered }
        }
        (ActivityKind::Agent, Of::Event) if runs_again(standing) => ActivityState::RunningAgain,
        _ => ActivityState::AsItStood,
    };
    let count = match r.of {
        Of::Run { count, .. } => count.clamp(1, u64::from(u32::MAX)) as u32,
        _ => 1,
    };
    let line = if ev.summary.trim().is_empty() {
        let who = actor(ev);
        match r.kind {
            ActivityKind::File => format!("{who} sent a file"),
            ActivityKind::Pin => format!("{who} changed a pin"),
            ActivityKind::WantsYou => format!("{who} asked something of you"),
            ActivityKind::Agent => format!("{who} stopped"),
            ActivityKind::Job => "A job ended".to_owned(),
            ActivityKind::People => format!("{} did something", text(ev, "by_person")),
            ActivityKind::Message => format!("{who} sent a message"),
            ActivityKind::Unknown => who,
        }
    } else {
        crate::engine::hooks::one_line(&ev.summary, 200)
    };
    let wording = if words && ev.summary.trim().is_empty() {
        Some(Box::new(ActivityWording::Generic))
    } else if words && ev.kind == EventKind::DaemonNotice && ev.payload["vault_signature"].is_string() {
        // Keep the old target, state and 200-character limit. Do not
        // send a grant, digest or any part of a clipped signature line.
        let p = &ev.payload;
        let signed = || {
            let (actor, repo, tag, role, id) = (item.by.as_ref()?, p["repo"].as_str()?, p["tag"].as_str()?, p["role"].as_str()?, p["item_id"].as_str()?);
            (line == format!("{actor} signed {repo} {tag} with the {role} key ({id})."))
                .then(|| Box::new(ActivityWording::Signed { repo: repo.into(), tag: tag.into(), role: role.into(), item: id.into() }))
        };
        signed()
    } else {
        None
    };
    ActivityItem { line, wording, target, state, count, ..item }
}

/// Whether an unknown-screen stall event `ev` for `handle` still stands now: the same agent
/// still exists in a stallable state (`Idle` or `QuotaExhausted` with no dialog), at least one
/// of its recorded `msg_ids` is still undelivered, no later delivery/state/lifecycle event
/// exists for that agent (`seq > ev.seq`), and the live run has neither cleared the stall nor
/// returned to its prompt.
fn stall_stands(ev: &ArmadaEvent, handle: &str, now: &Now) -> bool {
    let Some(agent) = now.agents.get(handle) else { return false };
    if ev.agent_id.as_deref().is_some_and(|id| id != agent.agent_id) {
        return false;
    }
    if !matches!(agent.state, AgentState::Idle | AgentState::QuotaExhausted { dialog: None, .. }) {
        return false;
    }
    let msg_ids: Vec<&str> = ev.payload.get("msg_ids").and_then(|v| v.as_array()).map(|arr| arr.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
    if !msg_ids.is_empty() && !msg_ids.iter().any(|id| now.kept_msg_ids.contains(*id)) {
        return false;
    }
    let agent_id = ev.agent_id.as_deref().unwrap_or(agent.agent_id.as_str());
    if now.moved_seq.get(agent_id).is_some_and(|&seq| seq > ev.seq) {
        return false;
    }
    if now.stall_cleared_seq.get(handle).is_some_and(|&seq| seq >= ev.seq) {
        return false;
    }
    if now.at_prompt.contains(handle) {
        return false;
    }
    true
}

/// Whether an agent whose state is `standing` runs again (after a stop, or its quota run out).
fn runs_again(standing: Option<&AgentState>) -> bool {
    standing.is_some_and(|s| s.is_live() && !matches!(s, AgentState::QuotaExhausted { .. } | AgentState::Unknown { .. }))
}

/// What every item of event `ev` starts as. A person's doing (People) is theirs, whichever
/// agent it was done to; the rest are their agent's, else the person's who did it.
fn base(ev: &ArmadaEvent, kind: ActivityKind) -> ActivityItem {
    let people = kind == ActivityKind::People;
    let by = ev.handle.clone().filter(|h| !h.starts_with('@')).filter(|_| !people);
    let named = (ev.handle.is_none() || people).then(|| person_named(ev)).flatten();
    let (person, known_by) = named.map_or((None, None), |p| (Some(p.name), p.known_by));
    ActivityItem {
        seq: ev.seq,
        seqs: vec![ev.seq],
        at_ms: ev.ts,
        since_ms: ev.ts,
        kind,
        by,
        person,
        known_by,
        answered_by: None,
        wording: None,
        line: ev.summary.clone(),
        target: ActivityTarget::Unknown,
        state: ActivityState::Open,
        count: 1,
        seen: false,
        archived: false,
        counted_to: None,
        kept_unread: false,
        uncounted: false,
        message: None,
        between_agents: false,
        file: None,
    }
}

fn text(ev: &ArmadaEvent, key: &str) -> String {
    ev.payload.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_owned()
}

/// The person event `ev` says did it, and how the host knew them where it says (none where
/// an older build wrote it).
fn person_named(ev: &ArmadaEvent) -> Option<PersonNamed> {
    let name = ev.payload.get("by_person").and_then(|v| v.as_str()).filter(|p| !p.is_empty())?.to_owned();
    let known_by = ev.payload.get("by_known").and_then(|k| serde_json::from_value(k.clone()).ok());
    Some(PersonNamed { name, known_by })
}

/// Project only the parts already shown in this row. Never send an event
/// payload as wording. It can contain an answer or settings the row omits.
fn people_words(ev: &ArmadaEvent, line: &str) -> Option<ActivityWording> {
    use ActivityWording as W;
    use crate::engine::hooks::one_line;
    let p = &ev.payload;
    let handle = ev.handle.clone().unwrap_or_default();
    let flag = |key: &str| p.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    let said = |key: &str| one_line(&text(ev, key), 160);
    Some(match ev.kind {
        EventKind::PeerMessage if p.get("pin").is_some() => W::Pressed { action: said("action"), title: said("title") },
        EventKind::PeerMessage if flag("as_command") => W::Command { handle, text: said("text") },
        EventKind::PeerMessage if is_reply(ev) => W::Replied { to: handle, text: words_in_line(&text(ev, "text")) },
        EventKind::PeerMessage => W::Message { handle, text: words_in_line(&text(ev, "text")) },
        EventKind::AgentStarted => W::Started { handle },
        EventKind::DrainRequested if flag("pause_only") => W::Paused { handle },
        EventKind::DrainRequested => W::WindDown { handle },
        EventKind::ApprovalResolved => W::Approval { handle, label: said("label") },
        EventKind::BoardUpdated => W::Board { section: parse_board_section(&said("section"))?, text: said("text"), removed: flag("removed") },
        EventKind::DaemonNotice => W::Conversation { handle, fresh: p["to"].is_null() },
        // PersonActed has a 200-character limit across the whole line. If
        // it was shortened, don't put the missing tail back on the wire.
        EventKind::PersonActed if line == ev.summary && p.get("port_change").is_some() => port_words(p)?,
        EventKind::PersonActed if line == ev.summary => action_words(p, handle)?,
        _ => return None,
    })
}

fn port_words(p: &serde_json::Value) -> Option<ActivityWording> {
    let port = u16::try_from(p["port"].as_u64()?).ok()?;
    let person = p["for"].as_str()?.to_owned();
    Some(match p["action"].as_str()? {
        "forwarded" => ActivityWording::PortForwarded { port, person },
        "changed the forward to" => ActivityWording::PortChanged { port, person },
        "stopped forwarding" => ActivityWording::PortStopped { port, person },
        _ => return None,
    })
}

fn action_words(p: &serde_json::Value, handle: String) -> Option<ActivityWording> {
    use ActivityWording as W;
    let part = |key: &str| p.get(key)?.as_str().map(str::to_owned);
    let name = || part("name");
    let title = || part("title");
    let text = || part("excerpt");
    Some(match p["did"].as_str().or_else(|| p["elevation"].as_str())? {
        "made" => W::MadeProject { name: name()?, folder: part("shown_folder")? },
        "renamed" => W::RenamedProject { from: part("from")?, to: part("to")? },
        "folder" => W::MovedProject { name: name()?, folder: part("shown_folder")? },
        "accent" => match part("to") {
            Some(accent) => W::ChangedAccent { name: name()?, accent },
            None => W::RemovedAccent { name: name()? },
        },
        "scrollback" => W::SetScrollback { lines: u32::try_from(p["lines"].as_u64()?).ok()? },
        "changed" if p["from_manifest"] == true => W::AppliedManifest { name: name()? },
        "made_lead" => W::MadeLead { handle, fork: p["from_fork"].as_bool()? },
        "updated_agent_screens" => W::HostScreensReloaded { release: p["release"].as_str()?.to_owned(), names: serde_json::from_value(p["names"].clone()).ok()? },
        "resumed" => W::Resumed { handle },
        "stopped" => W::Stopped { handle },
        "removed" => W::Removed { handle },
        "answered" => W::Answered { handle },
        "pin_fold" => {
            let fold = serde_json::from_value(p.get("fold")?.clone()).ok()?;
            if let Some(ids) = p["sections"].as_array() {
                if ids.len() == 1 {
                    W::FoldSection { title: title()?, section: part("section_title")?, fold }
                } else {
                    W::FoldSections { title: title()?, count: ids.len() as u64, fold }
                }
            } else if let Some(names) = p["pins"].as_array() {
                W::FoldPins { count: names.len() as u64, fold }
            } else {
                W::FoldPin { title: title()?, fold }
            }
        }
        "pin_got_it" => W::Acknowledged { title: title()? },
        "set" if p["setting"] == "keep_going_message" => W::KeepGoingMessage { handle },
        "set" if p["settings"].is_array() => W::ChangedSettings { handle, settings: serde_json::from_value(p["settings"].clone()).ok()? },
        "set" => W::Switched { handle, setting: part("setting")?, on: p["on"].as_bool()? },
        "held" => W::HeldCountdown { handle },
        "reminder_add" => W::AddedReminder { handle, text: text()? },
        "reminder_edit" => W::EditedReminder { handle, text: text()? },
        "reminder_remove" => W::RemovedReminder { handle, text: text()? },
        "reminder_given" => W::GaveReminder { handle, text: text()? },
        "changed_harness_or_model" => {
            let cli = |key: &str| {
                let kind: olo_armada_proto::CliKind = serde_json::from_value(p[key].get("cli")?.clone()).ok()?;
                Some(kind.display_name().to_owned())
            };
            let model = |key: &str| p[key]["model"].as_str().map(str::to_owned);
            let reported = part("reported_model");
            W::ChangedHarness { handle, from: cli("from")?, entry: reported.is_none(), from_model: reported.or_else(|| model("from")), to: cli("to")?, to_model: model("to") }
        }
        "granted" => W::Elevated { handle, minutes: p["minutes"].as_u64()?, until: p["until"].as_i64()? },
        "reset" => W::ResetElevation { handle, until: p["until"].as_i64()? },
        "ended" => W::EndedElevation { handle },
        _ => return None,
    })
}

/// What a person did ([`ActivityKind::People`]), in a line beginning with their name;
/// pressed, it goes to the agent it was done to, while it is there (or the Status Board's
/// entry).
fn people_item(ev: &ArmadaEvent, now: &Now) -> ActivityItem {
    let person = text(ev, "by_person");
    let handle = ev.handle.clone().unwrap_or_default();
    let flag = |key: &str| ev.payload.get(key).and_then(|v| v.as_bool()) == Some(true);
    let said = |key: &str| crate::engine::hooks::one_line(&text(ev, key), 160);
    let line = match ev.kind {
        EventKind::PeerMessage if ev.payload.get("pin").is_some() => format!("{person} pressed “{}” on the pin “{}”", said("action"), said("title")),
        EventKind::PeerMessage if flag("as_command") => format!("{person} gave {handle} its own command: {}", said("text")),
        EventKind::PeerMessage => message_line(&person, &handle, is_reply(ev), &words_in_line(&text(ev, "text"))),
        EventKind::AgentStarted => format!("{person} started {handle}"),
        EventKind::DrainRequested if flag("pause_only") => format!("{person} paused {handle}"),
        EventKind::DrainRequested => format!("{person} asked {handle} to wind down and save its work"),
        EventKind::ApprovalResolved => match said("label") {
            l if l.is_empty() => format!("{person} answered {handle}’s approval"),
            l => format!("{person} answered {handle}’s approval: {l}"),
        },
        EventKind::BoardUpdated if flag("removed") => format!("{person} took “{}” off the Status Board, from {}", said("text"), said("section")),
        EventKind::BoardUpdated => format!("{person} put “{}” under {} on the Status Board", said("text"), said("section")),
        EventKind::DaemonNotice if ev.payload.get("to").is_some_and(|to| !to.is_null()) => format!("{person} chose the conversation {handle} resumes"),
        EventKind::DaemonNotice => format!("{person} chose a new conversation for {handle}"),
        _ => crate::engine::hooks::one_line(&ev.summary, 200),
    };
    let target = match ev.kind {
        // (Taken off, it is nowhere to be shown.)
        EventKind::BoardUpdated if flag("removed") => ActivityTarget::Unknown,
        EventKind::BoardUpdated => ActivityTarget::Decision { entry_id: text(ev, "entry_id") },
        EventKind::DaemonNotice if now.agents.contains_key(&handle) => ActivityTarget::Conversation { handle },
        _ if now.agents.contains_key(&handle) => ActivityTarget::Agent { handle },
        _ => ActivityTarget::Unknown,
    };
    let message = olo_armada_proto::activity::says_message(ev.kind, &ev.payload).then(|| text(ev, "msg_id")).filter(|id| !id.is_empty());
    ActivityItem { line, target, message, ..base(ev, ActivityKind::People) }
}

/// Whether message `ev` answers another.
fn is_reply(ev: &ArmadaEvent) -> bool {
    ev.payload.get("reply_to").is_some_and(|v| v.is_string())
}

/// A message's row: who wrote or replied to whom, and its first words.
fn message_line(from: &str, to: &str, reply: bool, said: &str) -> String {
    match (reply, said.is_empty()) {
        (_, true) => format!("{from} sent {to} a message"),
        (true, false) => format!("{from} replied to {to}: {said}"),
        (false, false) => format!("{from} wrote to {to}: {said}"),
    }
}

/// An agent's message, a reply to a person or one to another agent ([`ActivityKind::Message`]),
/// in a line beginning with its writer's name. Pressed, it goes to the agent that wrote it,
/// or to the one it was written to where that one is another project's.
fn message_item(ev: &ArmadaEvent, now: &Now, words: bool) -> ActivityItem {
    let handle = ev.handle.clone().unwrap_or_default();
    let (from, to, reply) = if ev.kind == EventKind::MessageReplied {
        (handle.clone(), text(ev, "to_person"), true)
    } else {
        let from = crate::db::message_sender(&ev.tree_id, &ev.payload).unwrap_or_else(|| "?".to_owned());
        // (In the project it was sent from, its event is its writer's.)
        let to = match text(ev, "to_project") {
            project if project.is_empty() => handle.clone(),
            project => format!("{project}/{}", text(ev, "to")),
        };
        (from, to, is_reply(ev))
    };
    let said = words_in_line(&text(ev, "text"));
    let line = message_line(&from, &to, reply, &said);
    let wording = words.then(|| Box::new(if reply { ActivityWording::Replied { to, text: said } } else { ActivityWording::Message { handle: to, text: said } }));
    let target = [&from, &handle].into_iter().find(|h| now.agents.contains_key(h.as_str())).map_or(ActivityTarget::Unknown, |handle| ActivityTarget::Agent { handle: handle.clone() });
    let message = Some(text(ev, "msg_id")).filter(|id| !id.is_empty());
    let between_agents = ev.kind != EventKind::MessageReplied;
    ActivityItem { by: Some(from), person: None, known_by: None, line, wording, target, message, between_agents, ..base(ev, ActivityKind::Message) }
}

/// Use the same excerpt and the same omissions when writing the event
/// and reading it for Activity. A trust prompt never includes the call.
pub(super) fn approval_line(handle: &str, asked: &olo_armada_proto::ApprovalBox) -> (String, ActivityWording) {
    use super::hooks::one_line;
    if asked.unread {
        let what = match asked.tool.as_deref() {
            Some("Bash") => "run a command".to_owned(),
            tool => format!("use {}", tool.unwrap_or("a tool")),
        };
        let call = one_line(asked.command.as_deref().unwrap_or_default(), 200);
        let line = format!("{handle} asks to {what}: {call} (its box is taller than its terminal shows: a person answers it there)");
        return (line, ActivityWording::UnreadApproval { tool: asked.tool.clone(), call });
    }
    let summary = one_line(&asked.summary, 200);
    let call = asked.command.as_deref().filter(|_| asked.tool.as_deref() != Some(crate::harness::TRUST_TOOL)).map(|c| one_line(c, 200));
    let silent = asked.words_from == "hook_silent";
    let mut line = format!("{handle} asks: {summary}");
    if let Some(call) = &call {
        line.push_str(": ");
        line.push_str(call);
    }
    if silent {
        line.push_str(" (its hook said nothing of it: read from the screen)");
    }
    (line, ActivityWording::ApprovalNeeded { summary, call, silent })
}

fn ask_words(asked: &AgentState, handle: &str, line: &str) -> Option<ActivityWording> {
    let (shown, parts) = match asked {
        AgentState::WaitingApproval(b) => approval_line(handle, b),
        AgentState::WaitingQuestion(q) | AgentState::QueuedQuestion(q) => {
            let prompt = super::hooks::one_line(&q.prompt, 200);
            (format!("{handle} asks: {prompt}"), ActivityWording::Question { prompt, dialog: q.dialog.clone() })
        }
        _ => return None,
    };
    // An older host may have shown less of the call.
    (shown == line).then_some(parts)
}

fn stall_words(ev: &ArmadaEvent, handle: &str, line: &str) -> Option<ActivityWording> {
    let kept = ev.payload["messages_kept"].as_u64()?;
    let tries = ev.payload["tries"].as_u64()?;
    let sender = serde_json::from_value(ev.payload["oldest_sender"].clone()).ok()?;
    let first = ev.payload["first_words"].as_str()?;
    // Take a clipped excerpt from the displayed line. Never put the
    // hidden end of a message back into the reply.
    let prefix = super::deliver::held_prefix(handle, kept, tries, &sender);
    let inspect = format!("oa read {} {handle}", ev.tree_id);
    let full = format!("{prefix}{first}). Inspect with `{inspect}`");
    if full != ev.summary {
        return None;
    }
    let rest = line.strip_prefix(&prefix);
    let sender = rest.is_some().then_some(sender);
    let excerpt = rest.map(|shown| if shown.starts_with(first) { first } else { shown }.to_owned());
    let inspect = (line == full).then_some(inspect);
    Some(ActivityWording::UnknownScreen { kept, tries, sender, excerpt, inspect })
}

fn host_words(p: &serde_json::Value, kind: &str, target: &str) -> Option<ActivityWording> {
    use ActivityWording as W;
    if target.is_empty() {
        return None;
    }
    let target = target.to_owned();
    Some(match kind {
        "updated" => {
            let pieces = p["pieces"].as_array()?;
            let skills = pieces.iter().any(|piece| piece == "Skills");
            let screens = p["screens_updated"].as_bool().unwrap_or(false);
            // Older daemons named the previous release only in English.
            if pieces.len() != usize::from(skills) + usize::from(screens) || pieces.is_empty() {
                return None;
            }
            let from = p["screens_from"].as_str().filter(|s| screens && *s != target).map(str::to_owned);
            W::HostUpdated { target, skills, screens, from }
        }
        "needs_helper" => W::HostNeedsHelper { target },
        "held" => W::HostHeld { target, screens: Vec::new() },
        "failed" => W::HostFailed { target, reason: p["reason"].as_str()?.into() },
        _ => return None,
    })
}

fn settings_words(ev: &ArmadaEvent, handle: &str) -> Option<ActivityWording> {
    use olo_armada_proto::{FolderBrings, Whose};
    let whose: Whose = serde_json::from_value(ev.payload["whose"].clone()).ok()?;
    let brings: FolderBrings = serde_json::from_value(ev.payload["brings"].clone()).ok()?;
    let line = brings.sentences(whose).join(". ");
    let start = if whose == Whose::Account { "as " } else { "" };
    if line.is_empty() || ev.summary != format!("{start}{handle} started: {}", super::lower_first(&line)) {
        return None;
    }
    let clauses = brings.clauses(whose);
    let unread = if whose == Whose::Folder { brings.unread } else { Vec::new() };
    Some(ActivityWording::Settings { whose, clauses, unread })
}

fn account_words(ev: &ArmadaEvent) -> Option<Box<ActivityWording>> {
    use serde::Deserialize;
    let program = olo_armada_proto::CliKind::deserialize(ev.payload.get("program")?).ok()?;
    let step = olo_armada_proto::activity::AccountStep::deserialize(ev.payload.get("account_step")?).ok()?;
    Some(Box::new(ActivityWording::Account { program, step }))
}

/// The item event `ev` makes, as what it is about stands now.
fn event_item(ev: &ArmadaEvent, now: &Now, words: bool) -> Option<ActivityItem> {
    use ActivityWording as W;
    let who = actor(ev);
    // (A person's doing, or a message, of whichever kind of event: see `activity_of`.)
    match olo_armada_proto::activity::activity_of(ev.kind, ev.handle.as_deref(), &ev.payload) {
        Some((act::MESSAGE, _)) => return Some(message_item(ev, now, words)),
        Some((act::PEOPLE, _)) if ev.kind == EventKind::MessageReplied => return Some(message_item(ev, now, words)),
        Some((act::PEOPLE, _)) => return Some(people_item(ev, now)),
        _ => {}
    }
    match ev.kind {
        EventKind::FileSent => {
            let item_id = text(ev, "item_id");
            let file = now.files.get(&item_id).cloned();
            let size = ev.payload.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            // (Its note in a line: an agent's words, made one line and their hidden marks taken out.)
            let note = file.as_ref().map(|f| crate::engine::hooks::one_line(&f.note, 160)).filter(|n| !n.is_empty());
            let state = if now.file_ids.contains(&item_id) { ActivityState::Open } else { ActivityState::Removed };
            let name = text(ev, "name");
            let mut line = format!("{who} sent {name} ({})", olo_armada_proto::files::size_said(size));
            if let Some(note) = &note {
                line.push_str(": ");
                line.push_str(note);
            }
            let wording = words.then(|| Box::new(W::FileSent { name, size, note }));
            Some(ActivityItem { line, wording, target: ActivityTarget::File { item_id }, state, file, ..base(ev, ActivityKind::File) })
        }
        EventKind::PinAdded | EventKind::PinRemoved | EventKind::PinSourceSet | EventKind::PinSourceOff => {
            let (name, title) = (text(ev, "name"), text(ev, "title"));
            let state = if now.pins.contains(&name) { ActivityState::Open } else { ActivityState::Removed };
            let (line, parts) = match ev.kind {
                EventKind::PinAdded => (format!("{who} pinned “{title}”"), W::PinAdded { title }),
                EventKind::PinRemoved => (format!("{who} removed the pin “{title}”"), W::PinRemoved { title }),
                EventKind::PinSourceOff => match (text(ev, "from"), text(ev, "to")) {
                    (from, to) if !to.is_empty() => (format!("{who} gave the pin “{title}” to {to}: its source, {from}'s command, was taken off"), W::PinTransferred { title, from, to }),
                    _ => (format!("{who} took off the source of the pin “{title}”"), W::PinSourceOff { title }),
                },
                _ => {
                    let args: Vec<_> = ev.payload["command"].as_array().into_iter().flatten().filter_map(|w| w.as_str()).collect();
                    let seconds = ev.payload["every_secs"].as_u64().unwrap_or(0);
                    let command = crate::engine::hooks::one_line(&args.join(" "), 160);
                    let cwd = text(ev, "cwd");
                    (format!("{who} set the pin “{title}” to update itself: {command}, every {seconds} s, in {cwd}"), W::PinSourceSet { title, command, seconds, cwd })
                }
            };
            let wording = words.then(|| Box::new(parts));
            Some(ActivityItem { line, wording, target: ActivityTarget::Pin { name }, state, ..base(ev, ActivityKind::Pin) })
        }
        EventKind::ApprovalNeeded | EventKind::QuestionNeeded => {
            let handle = ev.handle.clone()?;
            let asked: AgentState = serde_json::from_value(ev.payload.clone()).ok()?;
            let standing = now.agents.get(&handle).map(|a| &a.state);
            let (target, still) = match &asked {
                AgentState::WaitingApproval(b) => {
                    let still = matches!(standing, Some(AgentState::WaitingApproval(s)) if s.approval_id == b.approval_id);
                    (ActivityTarget::Approval { handle, approval_id: b.approval_id.clone() }, still)
                }
                AgentState::WaitingQuestion(q) | AgentState::QueuedQuestion(q) => {
                    let still = matches!(standing, Some(AgentState::WaitingQuestion(s) | AgentState::QueuedQuestion(s)) if s.question_id == q.question_id);
                    (ActivityTarget::Question { handle, question_id: q.question_id.clone() }, still)
                }
                _ => return None,
            };
            let state = if still { ActivityState::Open } else { ActivityState::Answered };
            let answered_by = answered_by(&target, state, ev.seq, now);
            let wording = if words { ask_words(&asked, &who, &ev.summary).map(Box::new) } else { None };
            Some(ActivityItem { wording, target, state, answered_by, ..base(ev, ActivityKind::WantsYou) })
        }
        // (A pin's ask for the person: open while it stands; answered once they pressed the
        // pin or said Got It (who, by its key), or its owner took it back; gone with its pin.)
        EventKind::PinAsked => {
            let (name, ask_id) = (text(ev, "name"), text(ev, "ask_id"));
            let standing = now.pin_asks.get(&ask_id);
            let state = match (standing.is_some(), now.pins.contains(&name)) {
                (true, _) => ActivityState::Open,
                (false, true) => ActivityState::Answered,
                (false, false) => ActivityState::Removed,
            };
            let key = format!("pin-ask:{ask_id}");
            let answered_by = now.answers.get(&key).filter(|(seq, _)| state == ActivityState::Answered && *seq > ev.seq).map(|(_, by)| by.clone());
            // (Its words as they are while it stands: asked again, they changed, quietly.)
            let why = standing.filter(|w| !w.is_empty()).cloned().unwrap_or_else(|| text(ev, "why"));
            let waits = ev.payload.get("waits").and_then(|w| serde_json::from_value(w.clone()).ok());
            let title = text(ev, "title");
            let line = pin_ask_line(&who, &title, &why, waits);
            let wording = words.then(|| Box::new(W::PinAsked { title, waits, why }));
            Some(ActivityItem { line, wording, target: ActivityTarget::Pin { name }, state, answered_by, ..base(ev, ActivityKind::WantsYou) })
        }
        EventKind::DecisionAsked => {
            let entry_id = text(ev, "entry_id");
            let state = if now.decisions.contains(&entry_id) { ActivityState::Open } else { ActivityState::Answered };
            let target = ActivityTarget::Decision { entry_id };
            let answered_by = answered_by(&target, state, ev.seq, now);
            let text = text(ev, "text");
            let line = format!("{who} asks you to decide: {text}");
            let wording = words.then(|| Box::new(W::DecisionAsked { text }));
            Some(ActivityItem { line, wording, target, state, answered_by, ..base(ev, ActivityKind::WantsYou) })
        }
        EventKind::StateChanged | EventKind::DrainRequested if ev.payload["account_step"].is_object() => {
            let target = ev.handle.clone().map_or(ActivityTarget::Unknown, |handle| ActivityTarget::Agent { handle });
            let wording = if words { account_words(ev) } else { None };
            Some(ActivityItem { wording, target, state: ActivityState::AsItStood, ..base(ev, ActivityKind::Agent) })
        }
        EventKind::AgentExited | EventKind::StateChanged | EventKind::CutOff => {
            let handle = ev.handle.clone()?;
            let (line, parts) = match ev.kind {
                EventKind::StateChanged => {
                    let AgentState::QuotaExhausted { provider, dialog, .. } = serde_json::from_value(ev.payload.clone()).ok()? else { return None };
                    // (Its harness's menu at the limit, the person's alone to answer, said: what
                    // wants them.)
                    let menu = if dialog.is_some() { ": its menu is yours to answer" } else { "" };
                    (format!("{handle} ran out of quota ({provider}){menu}"), W::Quota { provider, menu: dialog.is_some() })
                }
                EventKind::CutOff => match ev.payload.get("why").and_then(|v| v.as_str()).filter(|why| !why.is_empty()) {
                    Some(why) => (format!("{handle} is cut off from the daemon: {why}"), W::CutOff { why: words.then(|| why.to_owned()) }),
                    None => (format!("{handle} is cut off from the daemon"), W::CutOff { why: None }),
                },
                _ => {
                    // (Ended as it started: its harness's own first line with its code, a
                    // setting its loader refused among them, never its code alone.)
                    let at_start = ev.payload.get("at_start").and_then(serde_json::Value::as_bool) == Some(true);
                    let said = ev.last_message.as_deref().filter(|_| at_start).and_then(|m| m.lines().map(str::trim).find(|l| !l.is_empty())).map(|l| crate::engine::hooks::one_line(l, 240));
                    match (ev.payload.get("code").and_then(|v| v.as_i64()), said) {
                        (Some(code), Some(said)) => (format!("{handle} stopped as it started: it exited with code {code}: {said}"), W::ExitAtStart { code, first: said }),
                        (Some(code), None) => (format!("{handle} stopped: it exited with code {code}"), W::Exited { code }),
                        (None, _) => (format!("{handle} stopped: it was lost as the host’s Olo Agent Armada restarted"), W::Lost),
                    }
                }
            };
            // (Its agent runs again now: said so, as an answered approval is. One cut off runs
            // on: again only once started again, in a run not cut off.)
            let state = if runs_again(now.agents.get(&handle).map(|a| &a.state)) && !now.cut_off.contains(&handle) { ActivityState::RunningAgain } else { ActivityState::Open };
            let wording = words.then(|| Box::new(parts));
            Some(ActivityItem { line, wording, target: ActivityTarget::Agent { handle }, state, ..base(ev, ActivityKind::Agent) })
        }
        // (An agent's conversation to choose: open while the marking it was raised by stands,
        // answered once a person chose, or it is marked again.)
        EventKind::DaemonNotice if ev.payload.get("conversation_to_choose").and_then(|v| v.as_bool()) == Some(true) && ev.payload.get("passed_over").is_none() => {
            let handle = ev.handle.clone()?;
            let at_ms = ev.payload.get("at_ms").and_then(|v| v.as_i64());
            let reported = ev.payload.get("reported").and_then(|v| v.as_str());
            let stands = at_ms.is_some()
                && now.agents.get(&handle).is_some_and(|a| ev.agent_id.as_deref().is_none_or(|id| id == a.agent_id) && a.unsure_at_ms == at_ms && a.unsure_reported.as_deref() == reported);
            let state = if stands { ActivityState::Open } else { ActivityState::Answered };
            let line = format!("{handle}’s conversation may have changed: choose the one it resumes");
            let target = ActivityTarget::Conversation { handle };
            let answered_by = answered_by(&target, state, ev.seq, now);
            let wording = words.then(|| Box::new(W::ChooseConversation));
            Some(ActivityItem { line, wording, target, state, answered_by, ..base(ev, ActivityKind::WantsYou) })
        }
        // (An agent with no lead holding kept messages behind an unknown screen: an item for
        // the person directing it, pointing to its terminal; Open while the stall stands, and
        // AsItStood once the agent moves past it.)
        EventKind::DaemonNotice if ev.payload.get("unknown_screen_hold").and_then(|v| v.as_bool()) == Some(true) && ev.payload.get("no_lead").and_then(|v| v.as_bool()) == Some(true) => {
            let handle = ev.handle.clone()?;
            let state = if stall_stands(ev, &handle, now) { ActivityState::Open } else { ActivityState::AsItStood };
            let line = crate::engine::hooks::one_line(&ev.summary, 200);
            let wording = if words { stall_words(ev, &handle, &line).map(Box::new) } else { None };
            Some(ActivityItem { line, wording, target: ActivityTarget::Agent { handle }, state, ..base(ev, ActivityKind::Agent) })
        }
        EventKind::DaemonNotice if ev.payload.get("port_change").is_some() => {
            let wording = port_words(&ev.payload).map(Box::new);
            Some(ActivityItem { wording, state: ActivityState::AsItStood, ..base(ev, ActivityKind::Agent) })
        }
        EventKind::DaemonNotice if ev.payload.get("vault_share_expired").is_some() || ev.payload.get("vault_share_refused").is_some() => {
            let wording = words
                .then(|| {
                    let p = &ev.payload;
                    if let Some(id) = p["vault_share_expired"].as_str() {
                        Some(W::ShareExpired { item: id.into() })
                    } else {
                        Some(W::ShareRefused { item: p["vault_share_refused"].as_str()?.into(), caller: p["refused_caller"].as_str()?.into() })
                    }
                })
                .flatten()
                .map(Box::new);
            Some(ActivityItem { wording, state: ActivityState::AsItStood, ..base(ev, ActivityKind::Agent) })
        }
        EventKind::DaemonNotice if ev.payload["account_operation"].is_string() => {
            let wording = if words { account_words(ev) } else { None };
            Some(ActivityItem { wording, state: ActivityState::AsItStood, ..base(ev, ActivityKind::Agent) })
        }
        EventKind::DaemonNotice if ev.payload.get("account_hold").is_some() => {
            let hold = serde_json::from_value(ev.payload["account_hold"].clone()).ok()?;
            let wording = Some(Box::new(ActivityWording::AccountHold { hold }));
            Some(ActivityItem { wording, ..base(ev, ActivityKind::Agent) })
        }
        // (Host piece catch-up: held, failed, or missing helper asks the person; a completed
        // upgrade is one quiet item naming every piece that moved.)
        EventKind::DaemonNotice if ev.payload.get("host_update").and_then(|v| v.as_str()).is_some() => {
            let kind = ev.payload.get("host_update").and_then(|v| v.as_str())?;
            let target_rel = ev.payload.get("target").and_then(|v| v.as_str()).unwrap_or_default();
            let wording = if words { host_words(&ev.payload, kind, target_rel).map(Box::new) } else { None };
            match kind {
                "updated" => Some(ActivityItem { wording, target: ActivityTarget::HostUpdate, state: ActivityState::Answered, ..base(ev, ActivityKind::Agent) }),
                "held" | "failed" | "needs_helper" => {
                    let still_open = now.host_pieces.as_ref().is_some_and(|hp| {
                        let same_target = target_rel.is_empty() || hp.daemon_release.as_deref() == Some(target_rel);
                        same_target
                            && match kind {
                                "held" => matches!(hp.screens.sync, olo_armada_proto::PieceSyncState::Held { .. }),
                                "failed" => matches!(hp.screens.sync, olo_armada_proto::PieceSyncState::Failed { .. }),
                                "needs_helper" => matches!(hp.screens.sync, olo_armada_proto::PieceSyncState::NeedsHelper),
                                _ => false,
                            }
                    });
                    let state = if still_open { ActivityState::Open } else { ActivityState::Answered };
                    let mut item = ActivityItem { wording, target: ActivityTarget::HostUpdate, state, ..base(ev, ActivityKind::WantsYou) };
                    if kind == "held" {
                        item.line = format!("Agent Screens will update to {target_rel} when the running screens stop.");
                    }
                    Some(item)
                }
                _ => None,
            }
        }
        // (What an agent's folder's settings (or the account's own Codex settings) bring,
        // told as it started: an item of its agent's, which wants nobody, said as the event
        // said it.)
        EventKind::FolderBringsChanged => {
            let handle = ev.handle.clone()?;
            let wording = if words { settings_words(ev, &handle).map(Box::new) } else { None };
            Some(ActivityItem { wording, target: ActivityTarget::Agent { handle }, state: ActivityState::Open, ..base(ev, ActivityKind::Agent) })
        }
        EventKind::DaemonNotice if ev.payload.get("codex_rate_limit_menu").is_some() => {
            let handle = ev.handle.clone()?;
            let wording = ev.payload["codex_rate_limit_menu"].as_str().filter(|_| words).map(|outcome| Box::new(W::CodexMenu { outcome: outcome.into() }));
            Some(ActivityItem { wording, target: ActivityTarget::Agent { handle }, state: ActivityState::AsItStood, ..base(ev, ActivityKind::Agent) })
        }
        EventKind::DaemonNotice if ev.payload.get("codex_filter_handover").and_then(|v| v.as_str()).is_some() => {
            let handle = ev.handle.clone()?;
            let outcome = ev.payload["codex_filter_handover"].as_str()?;
            let line = crate::engine::hooks::one_line(&ev.summary, 200);
            match outcome {
                "handover" => Some(ActivityItem { line, wording: None, target: ActivityTarget::Agent { handle }, state: ActivityState::AsItStood, ..base(ev, ActivityKind::Agent) }),
                "stopped" | "failed" => {
                    let standing = now.agents.get(&handle).map(|a| &a.state);
                    let open = match outcome {
                        "stopped" => matches!(standing, Some(AgentState::ContentFiltered { .. })),
                        _ => matches!(standing, Some(AgentState::ContentFiltered { .. })) || !runs_again(standing),
                    };
                    let state = if open { ActivityState::Open } else { ActivityState::Answered };
                    Some(ActivityItem { line, wording: None, target: ActivityTarget::Agent { handle }, state, ..base(ev, ActivityKind::WantsYou) })
                }
                _ => None,
            }
        }
        EventKind::JobFinished => {
            let job: olo_armada_proto::JobRecord = serde_json::from_value(ev.payload.clone()).ok()?;
            let line = match job.status {
                olo_armada_proto::JobStatus::Succeeded => format!("job {} passed", job.name),
                olo_armada_proto::JobStatus::Cancelled => format!("job {} was canceled", job.name),
                _ => format!("job {} failed ({})", job.name, job.exit_code.map_or_else(|| "no exit code".to_owned(), |c| format!("exit {c}"))),
            };
            let wording = words.then(|| {
                let code = match job.status {
                    olo_armada_proto::JobStatus::Succeeded | olo_armada_proto::JobStatus::Cancelled => None,
                    _ => job.exit_code,
                };
                Box::new(W::JobResult { name: job.name, status: job.status, code })
            });
            Some(ActivityItem { line, wording, target: ActivityTarget::Job { job_id: job.job_id }, ..base(ev, ActivityKind::Job) })
        }
        EventKind::JobAsking => {
            let job: olo_armada_proto::JobRecord = serde_json::from_value(ev.payload.clone()).ok().filter(|j: &olo_armada_proto::JobRecord| j.asking)?;
            let line = format!("job {} may be waiting at its terminal for an answer", job.name);
            let wording = words.then(|| Box::new(W::JobAsking { name: job.name }));
            Some(ActivityItem { line, wording, target: ActivityTarget::Job { job_id: job.job_id }, ..base(ev, ActivityKind::Job) })
        }
        _ => None,
    }
}

/// Who answered what an item asked (`target`, at `asked`), where a person did and it is
/// answered: after it was asked (an agent's conversation is asked of again by one key).
fn answered_by(target: &ActivityTarget, state: ActivityState, asked: u64, now: &Now) -> Option<PersonNamed> {
    let key = match target {
        ActivityTarget::Approval { approval_id, .. } => approval_id.clone(),
        ActivityTarget::Question { question_id, .. } => question_id.clone(),
        ActivityTarget::Decision { entry_id } => entry_id.clone(),
        ActivityTarget::Conversation { handle } => format!("conversation:{handle}"),
        _ => return None,
    };
    now.answers.get(&key).filter(|(seq, _)| state == ActivityState::Answered && *seq > asked).map(|(_, by)| by.clone())
}

/// Who did what `ev` says: its agent, or the person its payload names.
fn actor(ev: &ArmadaEvent) -> String {
    ev.handle.clone().or_else(|| ev.payload.get("by_person").and_then(|v| v.as_str()).map(str::to_owned)).unwrap_or_else(|| "someone".into())
}

/// A pin's changes in a line: which, how many times, by whom. Said to be one's only where
/// `alone` made them all; else whose was the last (`last`), and no one is given another's.
fn changed_line(alone: Option<&str>, last: &str, title: &str, count: u32) -> String {
    match (count, alone) {
        (1, _) => format!("{last} changed the pin “{title}”"),
        (n, Some(who)) => format!("{who} changed the pin “{title}” {n} times"),
        (n, None) => format!("The pin “{title}” was changed {n} times, last by {last}"),
    }
}

/// A pin's changes counted and not yet written, as a list needs them ([`Counts`]): how many, how
/// many of them the person has seen, when the first they haven't came, the event they are shown
/// on, who made those they haven't seen (all, where they have) where one did, and the last.
struct Counting {
    n: u64,
    seen: u64,
    from_ms: i64,
    last_seq: Option<u64>,
    alone: Option<String>,
    /// The person archived every one, or made themselves what came after those.
    archived: bool,
    /// They keep the row unread by their marks on these, and not by its event.
    kept_unread: bool,
    /// They looked at every one on a row they keep unread, or made themselves what came after.
    looked: bool,
    /// The last one's number ([`PinCounted`]).
    to: Option<u64>,
    last: Latest,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use olo_armada_proto::activity::ActivityReading;
    use olo_armada_proto::files::Delivery;
    use olo_armada_proto::pin_board::{LEFT, PinBand, PinBandAsk, PinCommentAsk, PinThreadFull, ReceiptState};
    use olo_armada_proto::pin_source::SourceAsk;
    use olo_armada_proto::project::OLD_TERMINALS;
    use olo_armada_proto::{AgentManifest, ApprovalBox, AuthLevel, BoardSection, CliKind, JobRecord, JobStatus, MessageEnvelope, QuestionBox, RpcEnvelope, TargetSelector, UserIdentity};

    use super::super::tests::{TestDir, agent_caller, project, test_engine};
    use super::*;

    /// Project `site`: `lead` (Claude Code, the project's lead), `b-1` below it, `b-2` below
    /// `b-1`, and `c-1` below the lead beside `b-1`.
    fn site(eng: &Arc<ArmadaEngine>) {
        project(eng, "site");
        for (handle, parent, cli) in [("lead", None, CliKind::Claude), ("b-1", Some("lead"), CliKind::Command), ("b-2", Some("b-1"), CliKind::Command), ("c-1", Some("lead"), CliKind::Command)] {
            let mut m = AgentManifest::minimal("site", handle, cli, "/srv/site");
            m.parent_handle = parent.map(Into::into);
            m.role = parent.is_none().then(|| "lead".into());
            let made = eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: m, start_now: false } });
            assert!(made.ok, "{handle}: {:?}", made.error);
        }
    }

    /// A person as a bridge from elsewhere stamps them, by their key.
    fn person(handle: &str) -> CallerContext {
        let user = UserIdentity { handle: handle.into(), email: String::new(), display_name: handle.into(), auth_level: AuthLevel::VerifiedKey { fingerprint: format!("SHA256:{handle}") } };
        CallerContext { user: Some(user), ..CallerContext::operator() }
    }

    fn ask(eng: &Arc<ArmadaEngine>, caller: &CallerContext, request: Request) -> Result<ResponseData, String> {
        let reply = eng.handle(RpcEnvelope { id: 2, caller: caller.clone(), request });
        if reply.ok { Ok(reply.data.unwrap_or(ResponseData::Ok)) } else { Err(format!("{:?}: {:?}", reply.error_code, reply.error)) }
    }

    /// A pin's view: a new pin needs one.
    fn a_view() -> serde_json::Value {
        serde_json::json!({ "type": "column", "children": [{ "type": "stat", "label": "Done", "value": "{{n}}" }, { "type": "button", "label": "Go", "action": "go" }] })
    }

    fn list(eng: &Arc<ArmadaEngine>, caller: &CallerContext, kinds: &[ActivityKind], archived: bool) -> ActivityPage {
        match ask(eng, caller, Request::ActivityList { tree_id: "site".into(), kinds: kinds.to_vec(), archived, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false }) {
            Ok(ResponseData::Activity(page)) => page,
            other => panic!("no page: {other:?}"),
        }
    }

    /// An agent's event, as the daemon's own parts write it.
    fn event(eng: &Arc<ArmadaEngine>, handle: &str, kind: EventKind, summary: &str, payload: serde_json::Value) -> u64 {
        let agent = eng.db.get_agent("site", handle).unwrap();
        eng.emit("site", Some(&agent.agent_id), Some(handle), kind, summary.into(), payload, None).unwrap().seq
    }

    /// A person's write held off past the busy wait by another program's write lock is
    /// refused to them, `busy`, in words they can act on, and nothing is changed; a read
    /// meanwhile is answered at once, never waiting on that lock. (Refused, it was "sqlite
    /// error: database is locked", `db_error`, as a broken database is told.)
    #[test]
    fn a_write_held_off_past_the_busy_wait_is_refused_in_words_and_a_read_is_not() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let ana = person("ana");
        event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "kept", "name": "report.pdf", "size": 2_100_000 }));
        let page = list(&eng, &ana, &[], false);
        assert_eq!(page.unseen, 1);
        let seqs = page.items.into_iter().flat_map(|i| i.seqs).collect();
        // (Another program's write, begun and held past the daemon's busy wait: closed as the
        // test ends, however it does.)
        let other = rusqlite::Connection::open(eng.db.path()).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let read = std::time::Instant::now();
        assert_eq!(list(&eng, &ana, &[], false).unseen, 1);
        assert!(read.elapsed() < Duration::from_secs(1), "a read waited on the write lock: {:?}", read.elapsed());
        let refused = super::super::tests::ask(&eng, &ana, Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to: None, unread: None });
        drop(other);
        assert_eq!((refused.ok, refused.error_code.as_deref()), (false, Some("busy")), "{:?}", refused.error);
        assert_eq!(refused.error.as_deref(), Some("Olo Agent Armada’s state on this host was held by another program for over 5 s, and nothing was changed: try again"));
        assert_eq!(list(&eng, &ana, &[], false).unseen, 1, "a refused mark changed something");
    }

    fn state(eng: &Arc<ArmadaEngine>, handle: &str, state: AgentState) {
        let mut agent = eng.db.get_agent("site", handle).unwrap();
        agent.state = state;
        eng.db.save_agent(&mut agent).unwrap();
    }

    /// The list is what concerns a person, each item as what it is about stands now: an
    /// approval asked again is one item, said answered once it is; a file taken off the
    /// host, removed; a decision moved off the board's Decisions, answered; a pin removed,
    /// removed; a clean exit, a job that succeeded, a state's change and a turn's end of an
    /// agent below the lead are none; what a person did themselves comes to them seen. An
    /// older app's list of sent files still answers.
    #[test]
    fn activity_lists_what_concerns_a_person_as_it_stands_now() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let asked = AgentState::WaitingApproval(ApprovalBox {
            approval_id: "ap-1".into(),
            tool: Some("Bash".into()),
            command: Some("rm -rf target".into()),
            summary: "Bash".into(),
            choices: Vec::new(),
            raw_box: String::new(),
            raised_at: now_ms(),
            reraise_count: 0,
            screen_key: String::new(),
            words_from: String::new(),
            shown_whole: true,
            unread: false,
        });
        state(&eng, "b-1", asked.clone());
        event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 asks to run: rm -rf target", serde_json::to_value(&asked).unwrap());
        event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 asks to run: rm -rf target", serde_json::to_value(&asked).unwrap());
        let kept = Delivery {
            item_id: "kept".into(),
            tree_id: "site".into(),
            kind: Default::default(),
            from_handle: "b-1".into(),
            from_agent_id: None,
            at_ms: now_ms(),
            name: "report.pdf".into(),
            size: 2_100_000,
            sha256: String::new(),
            note: "the numbers".into(),
            owner: Default::default(),
            pixels: None,
        };
        eng.db.save_delivery(&kept).unwrap();
        event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "kept", "name": "report.pdf", "size": 2_100_000 }));
        event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "gone", "name": "old.log", "size": 10 }));
        event(&eng, "c-1", EventKind::AgentExited, "exited", serde_json::json!({ "code": 0 }));
        event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        event(&eng, "b-1", EventKind::StateChanged, "running", serde_json::to_value(AgentState::Working).unwrap());
        event(&eng, "b-1", EventKind::AgentIdle, "idle", serde_json::Value::Null);
        let quota = AgentState::QuotaExhausted { provider: "anthropic".into(), account: None, reset_at: None, detail: String::new(), dialog: Some(olo_armada_proto::CLAUDE_LIMIT_MENU_DIALOG.into()) };
        event(&eng, "c-1", EventKind::StateChanged, "out of quota", serde_json::to_value(&quota).unwrap());
        // (Its menu at the limit gone, still out of quota: no second item.)
        let mut still = serde_json::to_value(&quota).unwrap();
        still["still"] = true.into();
        event(&eng, "c-1", EventKind::StateChanged, "still out of quota", still);
        let job = |id: &str, status| JobRecord {
            job_id: id.into(),
            tree_id: "site".into(),
            requested_by: Some("b-1".into()),
            name: format!("build-{id}"),
            command: vec!["true".into()],
            cwd: "/srv/site".into(),
            lock_name: None,
            slot_name: None,
            status,
            exit_code: Some(if status == JobStatus::Failed { 101 } else { 0 }),
            output_path: None,
            output_path_bytes: None,
            summary: None,
            retry_on_capacity: false,
            retries: 0,
            created_at: now_ms(),
            started_at: None,
            finished_at: None,
            signal: None,
            start_error: None,
            cancelled_by: None,
            quiet: false,
            pid: None,
            pid_started: None,
            end_unknown: None, rerun_by: None, rerun_of: None, cancel_asked: false, tty: false, asking: false, archived_at: None, archived_by: None,
        };
        event(&eng, "b-1", EventKind::JobFinished, "failed", serde_json::to_value(job("j-1", JobStatus::Failed)).unwrap());
        event(&eng, "b-1", EventKind::JobFinished, "succeeded", serde_json::to_value(job("j-2", JobStatus::Succeeded)).unwrap());
        let b1 = agent_caller(&eng, "site", "b-1");
        let Ok(ResponseData::Board(board)) = ask(&eng, &b1, Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: "Ship on Friday?".into(), owner: None }) else { panic!("no board") };
        let decision = board.iter().find(|e| e.text == "Ship on Friday?").unwrap().id.clone();
        let ana = person("ana");
        ask(
            &eng,
            &ana,
            Request::PinSet {
                tree_id: "site".into(),
                name: "release".into(),
                title: Some("Release".into()),
                view: Some(a_view()),
                data: None,
                owner: Some("b-1".into()),
                wide: None,
                pictures: None,
                look: false,
                kind: None,
                board: None,
            },
        )
        .unwrap();
        ask(&eng, &ana, Request::PinRemove { tree_id: "site".into(), name: "release".into() }).unwrap();

        let kim = person("kim");
        let said = |page: &ActivityPage| page.items.iter().map(|i| (i.kind, i.line.clone(), i.state)).collect::<Vec<_>>();
        let page = list(&eng, &kim, &[], false);
        let open = ActivityState::Open;
        assert_eq!(
            said(&page),
            vec![
                (ActivityKind::Pin, "ana removed the pin “Release”".into(), ActivityState::Removed),
                (ActivityKind::Pin, "ana pinned “Release”".into(), ActivityState::Removed),
                (ActivityKind::WantsYou, "b-1 asks you to decide: Ship on Friday?".into(), open),
                (ActivityKind::Job, "job build-j-1 failed (exit 101)".into(), open),
                (ActivityKind::Agent, "c-1 ran out of quota (anthropic): its menu is yours to answer".into(), open),
                (ActivityKind::Agent, "b-2 stopped: it exited with code 1".into(), open),
                (ActivityKind::File, "b-1 sent old.log (10\u{a0}bytes)".into(), ActivityState::Removed),
                (ActivityKind::File, "b-1 sent report.pdf (2.1\u{a0}MB): the numbers".into(), open),
                (ActivityKind::WantsYou, "b-1 asks to run: rm -rf target".into(), open),
            ],
        );
        assert_eq!(page.items.iter().find(|i| i.kind == ActivityKind::File && i.state == open).and_then(|i| i.file.as_ref()).map(|f| f.item_id.as_str()), Some("kept"));
        // This old host used a shorter approval line. Its payload cannot
        // restore a command or other words absent from that line.
        assert!(page.items[..8].iter().all(|row| row.wording.is_some()));
        assert!(page.items[8].wording.is_none());
        assert_eq!((page.unseen, page.total), (9, 9));
        // (Answered: the box gone from the agent, the entry moved off Decisions.)
        state(&eng, "b-1", AgentState::Working);
        ask(&eng, &kim, Request::BoardMove { tree_id: "site".into(), entry_id: decision, section: BoardSection::Next, owner: None }).unwrap();
        let wants = list(&eng, &kim, &[ActivityKind::WantsYou], false);
        assert_eq!(wants.items.iter().map(|i| i.state).collect::<Vec<_>>(), vec![ActivityState::Answered, ActivityState::Answered]);
        assert_eq!(wants.total, 2);
        // (What a person did themselves is no news to them, a pin or a decision; to another
        // person it is.)
        ask(&eng, &ana, Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: "Rename the site?".into(), owner: None }).unwrap();
        let newest = |caller: &CallerContext| {
            let page = list(&eng, caller, &[], false);
            (page.items[0].line.clone(), page.items[0].seen, page.unseen)
        };
        assert_eq!(newest(&ana), ("ana asks you to decide: Rename the site?".to_owned(), true, 7));
        assert_eq!(newest(&kim), ("ana asks you to decide: Rename the site?".to_owned(), false, 10));
        // (An agent stopped on a failure that runs again says so; one lost as the daemon
        // restarted stopped on no failure of its own, and is listed.)
        state(&eng, "b-2", AgentState::Working);
        event(&eng, "c-1", EventKind::AgentExited, "lost", serde_json::json!({ "reconciled_on_startup": true, "terminal": false }));
        assert_eq!(
            said(&list(&eng, &kim, &[ActivityKind::Agent], false)),
            vec![
                (ActivityKind::Agent, "c-1 stopped: it was lost as the host’s Olo Agent Armada restarted".into(), open),
                (ActivityKind::Agent, "c-1 ran out of quota (anthropic): its menu is yours to answer".into(), open),
                (ActivityKind::Agent, "b-2 stopped: it exited with code 1".into(), ActivityState::RunningAgain),
            ],
        );
        // (An older app asks for what was sent as it did.)
        let Ok(ResponseData::Deliveries(sent)) = ask(&eng, &kim, Request::DeliveryList { tree_id: "site".into() }) else { panic!("no deliveries") };
        assert_eq!(sent.iter().map(|d| d.item_id.as_str()).collect::<Vec<_>>(), vec!["kept"]);
    }

    #[test]
    fn pin_updates_reach_both_windows_and_hold_presses_until_publish_or_expiry() {
        let (eng, _dir) = test_engine();
        site(&eng);
        for handle in ["lead", "b-1", "b-2"] {
            let mut agent = eng.db.get_agent("site", handle).unwrap();
            agent.state = AgentState::Working;
            eng.db.save_agent(&mut agent).unwrap();
        }
        let owner = agent_caller(&eng, "site", "b-1");
        let lead = agent_caller(&eng, "site", "lead");
        let peer = agent_caller(&eng, "site", "b-2");
        let op = CallerContext::operator();
        let set =
            |view, owner| Request::PinSet { tree_id: "site".into(), name: "build".into(), title: None, view, data: None, owner, wide: None, pictures: None, look: false, kind: None, board: None };
        ask(&eng, &owner, set(Some(a_view()), None)).unwrap();
        let report = |percent, clear| Request::PinUpdating { tree_id: "site".into(), name: "build".into(), note: None, percent, clear };
        let listed = || {
            let ResponseData::Pins(pins) = ask(&eng, &op, Request::PinList { tree_id: "site".into() }).unwrap() else { panic!() };
            pins[0].updating.clone()
        };
        assert!(ask(&eng, &peer, report(Some(1), false)).is_err());
        assert!(ask(&eng, &owner, report(Some(101), false)).is_err());
        let windows = [eng.subscribe_push(), eng.subscribe_push()];
        let pushed = |active| {
            let until = Instant::now() + Duration::from_secs(10);
            for window in &windows {
                loop {
                    if let ServerPush::PinsUpdated { pins, .. } = window.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap()
                        && pins[0].updating.is_some() == active
                    {
                        assert_eq!(pins[0].updating, listed());
                        break;
                    }
                }
            }
        };
        ask(&eng, &owner, report(Some(42), false)).unwrap();
        pushed(true);
        assert_eq!(listed().unwrap().percent, Some(42));
        assert!(eng.db.get_pin("site", "build").unwrap().unwrap().updating.is_none());
        let press = Request::PinAction {
            owner_id: None,
            expected_created_at: None,
            tree_id: "site".into(),
            name: "build".into(),
            action: "go".into(),
            values: serde_json::Value::Null,
            attached: None,
            grid: None,
            ticked: None,
        };
        assert!(ask(&eng, &op, press).unwrap_err().contains("pin_updating"));
        assert!(ask(&eng, &owner, set(Some(serde_json::Value::Null), None)).is_err());
        assert!(listed().is_some());
        ask(&eng, &owner, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({"n":4}), merge: false, look: false }).unwrap();
        pushed(false);
        ask(&eng, &lead, report(None, false)).unwrap();
        assert_eq!(listed().unwrap().by, "lead");
        ask(&eng, &owner, report(None, true)).unwrap();
        assert!(listed().is_none());
        ask(&eng, &lead, report(None, false)).unwrap();
        pushed(true);
        // Move the deadline forward so both windows have to hear the expiry from the writer.
        eng.pin_changes.pending.lock().unwrap().updating.values_mut().next().unwrap().until = Instant::now();
        eng.pin_changes.woken.notify_all();
        pushed(false);
        for handle in ["lead", "b-1"] {
            ask(&eng, &lead, report(None, false)).unwrap();
            let mut agent = eng.db.get_agent("site", handle).unwrap();
            agent.state = AgentState::Stopped;
            eng.broadcast(ServerPush::AgentUpdated(eng.view_of(&agent)));
            assert!(listed().is_none());
        }
        ask(&eng, &owner, report(None, false)).unwrap();
        ask(&eng, &owner, set(Some(a_view()), None)).unwrap();
        assert!(listed().is_none());
        ask(&eng, &owner, report(None, false)).unwrap();
        ask(&eng, &op, set(None, Some("b-2".into()))).unwrap();
        assert!(listed().is_none());
    }

    /// A pin changed every 100 ms for 3 s is one event and one item: the first change told
    /// at once, the rest counted, and the item says them all. What was counted is written as
    /// the daemon hands itself over, and is still that one item; a person who saw the item,
    /// counted changes and all, isn't told of them again once written.
    #[test]
    fn a_pin_changed_every_100_ms_for_3_s_is_one_event_one_item_and_a_push_a_second() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let b1 = agent_caller(&eng, "site", "b-1");
        let pushes = eng.subscribe_push();
        let began = std::time::Instant::now();
        ask(
            &eng,
            &b1,
            Request::PinSet {
                tree_id: "site".into(),
                name: "build".into(),
                title: Some("Build".into()),
                view: Some(a_view()),
                data: Some(serde_json::json!({ "n": 0 })),
                owner: None,
                wide: None,
                pictures: None,
                look: false,
                kind: None,
                board: None,
            },
        )
        .unwrap();
        for n in 1..=30 {
            ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": n }), merge: false, look: false }).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
        let changed = || eng.db.list_events_since("site", 0, &[EventKind::PinChanged], 100).unwrap();
        assert_eq!(changed().len(), 1, "{:?}", changed());
        let items = |eng: &Arc<ArmadaEngine>| list(eng, &person("kim"), &[ActivityKind::Pin], false).items.into_iter().map(|i| i.line).collect::<Vec<_>>();
        assert_eq!(items(&eng), vec!["b-1 changed the pin “Build” 30 times".to_owned(), "b-1 pinned “Build”".to_owned()]);
        // (Ana sees the list as it is, counted changes and all: none of it is news to her
        // once they are written.)
        let ana = person("ana");
        let seqs = list(&eng, &ana, &[], false).items.into_iter().flat_map(|i| i.seqs).collect();
        ask(&eng, &ana, Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        // (The apps told once a second, the first at once, the last the newest: waited for,
        // the writer making its held push by the real clock, later on a busy computer: a
        // fixed second and 0.3 s heard 26 and 28 of 30 last. 30 s is only a busy computer's.)
        let mut told: Vec<serde_json::Value> = Vec::new();
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while told.last() != Some(&serde_json::json!(30)) {
            match pushes.recv_timeout(until.saturating_duration_since(std::time::Instant::now())) {
                Ok(ServerPush::PinsUpdated { pins, .. }) => told.push(pins[0].data["n"].clone()),
                Ok(_) => {}
                Err(_) => panic!("the newest, 30, not pushed in 30 s; pushed: {told:?}"),
            }
        }
        // (However loaded the machine: the first at once, then never two in a second.)
        let most = 1 + began.elapsed().as_millis().div_ceil(PINS_PUSHED_EVERY.as_millis()) as usize;
        assert!((2..=most).contains(&told.len()), "{} pushes in {:?}: {told:?}", told.len(), began.elapsed());
        assert_eq!((told.first(), told.last()), (Some(&serde_json::json!(0)), Some(&serde_json::json!(30))));
        eng.write_counted_pin_changes();
        assert_eq!(changed().iter().map(|e| e.payload["count"].as_u64()).collect::<Vec<_>>(), vec![Some(1), Some(29)]);
        assert_eq!(items(&eng), vec!["b-1 changed the pin “Build” 30 times".to_owned(), "b-1 pinned “Build”".to_owned()]);
        assert_eq!(list(&eng, &ana, &[], false).unseen, 0);
    }

    /// A job's end is the person's to hear where it failed, whoever asked for it, and where a
    /// person asked for it or ran it again, however it ended; an agent's own that passed or
    /// was cancelled is that agent's; a quiet one's (`--quiet`) is news only where it failed.
    /// Its line says how it ended. (B5. Before: a job a person asked for that passed was told
    /// to nobody, and every job's line said it failed.)
    #[test]
    fn a_persons_job_is_listed_however_it_ends_an_agents_when_it_fails() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let job = |id: &str, status, by: &str, rerun_by: Option<&str>, quiet: bool| JobRecord {
            job_id: id.into(),
            tree_id: "site".into(),
            requested_by: Some(by.into()),
            name: format!("build-{id}"),
            command: vec!["true".into()],
            cwd: "/srv/site".into(),
            lock_name: None,
            slot_name: None,
            status,
            exit_code: match status {
                JobStatus::Failed => Some(101),
                JobStatus::Succeeded => Some(0),
                _ => None,
            },
            output_path: None,
            output_path_bytes: None,
            summary: None,
            retry_on_capacity: false,
            retries: 0,
            created_at: now_ms(),
            started_at: None,
            finished_at: None,
            signal: None,
            start_error: None,
            cancelled_by: None,
            quiet,
            pid: None,
            pid_started: None,
            end_unknown: None,
            rerun_by: rerun_by.map(Into::into),
            rerun_of: rerun_by.map(|_| "j-0".into()),
            cancel_asked: false,
            tty: false,
            asking: false,
            archived_at: None,
            archived_by: None,
        };
        for (id, status, by, again, quiet) in [
            ("j-1", JobStatus::Failed, "b-1", None, false),
            ("j-2", JobStatus::Succeeded, "b-1", None, false),
            ("j-3", JobStatus::Cancelled, "b-1", None, false),
            ("j-4", JobStatus::Succeeded, "@ana", None, false),
            ("j-5", JobStatus::Cancelled, "@ana", None, false),
            ("j-6", JobStatus::Succeeded, "b-1", Some("@ana"), false),
            ("j-7", JobStatus::Succeeded, "@ana", None, true),
            ("j-8", JobStatus::Failed, "@ana", None, true),
        ] {
            // (As the runner writes it: by its agent, or by nobody for a person's.)
            let agent = (!by.starts_with('@')).then(|| eng.db.get_agent("site", by).unwrap().agent_id);
            let handle = (!by.starts_with('@')).then_some(by);
            eng.emit("site", agent.as_deref(), handle, EventKind::JobFinished, format!("job {id} ended"), serde_json::to_value(job(id, status, by, again, quiet)).unwrap(), None).unwrap();
        }
        let page = list(&eng, &person("sam"), &[ActivityKind::Job], false);
        let lines = page.items.iter().map(|i| i.line.as_str()).collect::<Vec<_>>();
        assert_eq!(lines, ["job build-j-8 failed (exit 101)", "job build-j-6 passed", "job build-j-5 was canceled", "job build-j-4 passed", "job build-j-1 failed (exit 101)"]);
        super::super::tests::ended(eng);
    }

    /// The list in each order a person can choose, both ways, and paged in it: by when
    /// (oldest first, or newest as it comes); by who (by name, the newest first among one
    /// name's, one with no one under Who after the rest either way); by what (files, then
    /// agents, then jobs, as the Show menu lists them, each by its words, then the newest
    /// first); and a sorted list's pages, by `skip`, make up the whole in that order.
    #[test]
    fn the_list_comes_in_the_order_asked_and_pages_in_it() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let job = |id: &str, by: &str| serde_json::json!({ "job_id": id, "tree_id": "site", "requested_by": by, "name": format!("build-{id}"), "command": ["true"], "cwd": "/srv/site", "status": "failed", "exit_code": 101, "created_at": now_ms() });
        let s1 = event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        let s2 = event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-2", "name": "report.pdf", "size": 10 }));
        let s3 = event(&eng, "c-1", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        // (A person's job: by nobody the list can name.)
        let s4 = eng.emit("site", None, None, EventKind::JobFinished, "failed".into(), job("j-1", "@ana"), None).unwrap().seq;
        let s5 = event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-5", "name": "notes.txt", "size": 10 }));
        let s6 = event(&eng, "c-1", EventKind::JobFinished, "failed", job("j-2", "c-1"));
        let sam = person("sam");
        let sorted = |by, up, skip, limit| match ask(
            &eng,
            &sam,
            Request::ActivityList { tree_id: "site".into(), kinds: Vec::new(), archived: false, before_seq: None, limit, news_after: None, sort: Some(ActivitySort { by, up }), skip, counts: false },
        ) {
            Ok(ResponseData::Activity(page)) => page,
            other => panic!("no page: {other:?}"),
        };
        let seqs = |page: &ActivityPage| page.items.iter().map(|i| i.seq).collect::<Vec<u64>>();
        let newest = list(&eng, &sam, &[], false);
        assert_eq!(seqs(&newest), [s6, s5, s4, s3, s2, s1], "as it comes: {:?}", newest.items.iter().map(|i| &i.line).collect::<Vec<_>>());
        for (by, up, order) in [
            (ActivitySortBy::When, true, [s1, s2, s3, s4, s5, s6]),
            (ActivitySortBy::When, false, [s6, s5, s4, s3, s2, s1]),
            (ActivitySortBy::Who, true, [s5, s2, s1, s6, s3, s4]),
            (ActivitySortBy::Who, false, [s6, s3, s1, s5, s2, s4]),
            (ActivitySortBy::What, true, [s5, s2, s1, s3, s4, s6]),
            (ActivitySortBy::What, false, [s6, s4, s3, s1, s2, s5]),
        ] {
            let whole = sorted(by, up, 0, 0);
            assert_eq!((seqs(&whole), whole.total, whole.more), (order.to_vec(), 6, false), "{by:?}, up {up}: {:?}", whole.items.iter().map(|i| &i.line).collect::<Vec<_>>());
            let pages: Vec<ActivityPage> = [0, 4].into_iter().map(|skip| sorted(by, up, skip, 4)).collect();
            assert_eq!(pages.iter().map(|p| p.more).collect::<Vec<_>>(), [true, false], "{by:?}, up {up}");
            assert_eq!(pages.iter().flat_map(seqs).collect::<Vec<_>>(), order, "{by:?}, up {up}: its pages, one after another");
        }
        super::super::tests::ended(eng);
    }

    /// A failed job's line is news to nobody once the job is archived: shown seen and
    /// counted for no person, whoever archived it; put back, it is news again to those who
    /// hadn't seen it. (Before: a failed job stayed in every person's count till each saw its
    /// line, archived or not.)
    #[test]
    fn an_archived_jobs_line_is_news_to_nobody() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let job: JobRecord = serde_json::from_value(serde_json::json!({ "job_id": "j-1", "tree_id": "site", "requested_by": "b-1", "name": "build", "command": ["false"], "cwd": "/srv/site", "status": "failed", "exit_code": 1, "created_at": 1, "started_at": 1, "finished_at": 2 })).unwrap();
        eng.db.save_job(&job).unwrap();
        let agent = eng.db.get_agent("site", "b-1").unwrap().agent_id;
        eng.emit("site", Some(&agent), Some("b-1"), EventKind::JobFinished, "job build ended".into(), serde_json::to_value(&job).unwrap(), None).unwrap();
        let news = |who: &str| {
            let page = list(&eng, &person(who), &[], false);
            (page.unseen, page.items.iter().find(|i| i.kind == ActivityKind::Job).map(|i| i.seen))
        };
        assert_eq!(news("sam"), (1, Some(false)));
        let archive = |archived: bool| ask(&eng, &person("ana"), Request::JobArchive { job_ids: vec!["j-1".into()], archived }).unwrap();
        archive(true);
        assert_eq!((news("sam"), news("ana")), ((0, Some(true)), (0, Some(true))), "an archived job's line still news");
        archive(false);
        assert_eq!(news("sam"), (1, Some(false)));
        // (Kept unread by sam, before its job is archived or after, it is news to sam alone,
        // till sam reads it. Before: Mark as Unread did nothing to it.)
        let line = list(&eng, &person("sam"), &[ActivityKind::Job], false).items[0].seq;
        let keep = |unread: bool| {
            let mark = Request::ActivityMark { tree_id: "site".into(), seqs: vec![line], seen: Some(!unread), archived: None, unread: Some(unread), counted_to: None };
            ask(&eng, &person("sam"), mark).unwrap();
        };
        for before in [true, false] {
            if before {
                keep(true);
                archive(true);
            } else {
                archive(true);
                keep(true);
            }
            assert_eq!((news("sam"), news("ana")), ((1, Some(false)), (0, Some(true))), "kept unread before its job was archived: {before}");
            keep(false);
            assert_eq!(news("sam"), (0, Some(true)));
            archive(false);
        }
        super::super::tests::ended(eng);
    }

    /// What one person sees or archives is theirs: another, through another key, still has
    /// it new; an app on this computer by the first one's handle is them, one person with
    /// one set of marks (each record says how the host knew them); an agent has no marks to
    /// put.
    #[test]
    fn marks_are_each_persons_own() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let seq = event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        let ana = person("ana");
        ask(&eng, &ana, Request::ActivityMark { tree_id: "site".into(), seqs: vec![seq], seen: Some(true), archived: Some(true), counted_to: None, unread: None }).unwrap();
        let theirs = list(&eng, &ana, &[], true);
        assert_eq!((theirs.items.len(), theirs.items[0].seen, theirs.items[0].archived, theirs.unseen), (1, true, true, 0));
        assert!(list(&eng, &ana, &[], false).items.is_empty());
        let page = list(&eng, &person("kim"), &[], false);
        assert_eq!((page.items.len(), page.items[0].seen, page.unseen), (1, false, 1));
        let theirs_here = list(&eng, &local("ana"), &[], true);
        assert_eq!((theirs_here.items.len(), theirs_here.items[0].seen, theirs_here.unseen), (1, true, 0));
        let refused =
            ask(&eng, &agent_caller(&eng, "site", "lead"), Request::ActivityMark { tree_id: "site".into(), seqs: vec![seq], seen: Some(true), archived: None, counted_to: None, unread: None });
        assert!(refused.is_err_and(|e| e.contains("persons_marks")));
    }

    /// A turn's end told again with its words (`corrects`: its record wrote them after its
    /// screen showed it at rest) is that turn's end to a person: its row has the later's
    /// words and stays as each person marked the earlier, seen or archived; a mark put on the
    /// earlier once the later has come (by an app that listed the earlier) is on the later
    /// too; and the later is no news to an app that had heard of the earlier. (Before: the
    /// later was the agent's newest turn's end, unmarked: what a person had seen was new
    /// again, and noted again.)
    #[test]
    fn a_turns_end_told_again_stays_as_a_person_marked_it() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let mut lead = eng.db.get_agent("site", "lead").unwrap();
        (lead.state, lead.wait_state) = (AgentState::Idle, WaitState::WaitingForLead);
        eng.db.save_agent(&mut lead).unwrap();
        let (ana, kim) = (person("ana"), person("kim"));
        let mark = |seq: u64, seen: Option<bool>, archived: Option<bool>| {
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: vec![seq], seen, archived, counted_to: None, unread: None }).unwrap()
        };
        let ended = || event(&eng, "lead", EventKind::AgentIdle, "lead -> idle", serde_json::to_value(AgentState::Idle).unwrap());
        // (Told again as the daemon tells it: the agent's state, and the turn's end it corrects.)
        let again = |words: &str| {
            let mut lead = eng.db.get_agent("site", "lead").unwrap();
            lead.last_message = Some(words.into());
            eng.db.save_agent(&mut lead).unwrap();
            event(&eng, "lead", EventKind::AgentIdle, "lead -> idle (final turn text)", eng.correcting(&lead))
        };
        let rows = |who: &CallerContext, archived: bool| list(&eng, who, &[ActivityKind::Agent], archived).items.iter().map(|i| (i.seq, i.line.clone(), i.seen, i.archived)).collect::<Vec<_>>();
        let news = |after: u64| match ask(
            &eng,
            &kim,
            Request::ActivityList { tree_id: "site".into(), kinds: Vec::new(), archived: false, before_seq: None, limit: 0, news_after: Some(after), sort: None, skip: 0, counts: false },
        ) {
            Ok(ResponseData::Activity(page)) => page.news.iter().map(|i| i.seq).collect::<Vec<_>>(),
            other => panic!("no page: {other:?}"),
        };

        let first = ended();
        mark(first, Some(true), None);
        let second = again("Done: the site is up.");
        let line = "lead is waiting for you: Done: the site is up.".to_owned();
        assert_eq!(rows(&kim, false), vec![(second, line.clone(), true, false)], "seen, told again");
        assert_eq!(rows(&ana, false), vec![(second, line, false, false)], "another person's marks are theirs");
        mark(second, None, Some(true));
        let third = again("Done: the site is up, and its docs.");
        assert_eq!(rows(&kim, true), vec![(third, "lead is waiting for you: Done: the site is up, and its docs.".into(), true, true)], "archived, told again");
        assert!(rows(&kim, false).is_empty());

        // (A turn after: told again before an app that listed its end marks it.)
        let fourth = ended();
        let fifth = again("Ready for review.");
        assert_eq!(news(fourth), Vec::<u64>::new(), "an app that heard of its end isn't told it again");
        assert_eq!(news(fourth - 1), vec![fifth], "one that hadn't is told it once");
        mark(fourth, Some(true), None);
        assert_eq!(rows(&kim, false), vec![(fifth, "lead is waiting for you: Ready for review.".into(), true, false)], "its earlier marked after it came");
    }

    /// An agent that isn't the lead lists what it and the agents below it did, never a
    /// sibling's; the lead lists the tree's.
    #[test]
    fn an_agent_lists_its_own_and_those_below_it() {
        let (eng, _dir) = test_engine();
        site(&eng);
        for handle in ["b-1", "b-2", "c-1"] {
            event(&eng, handle, EventKind::AgentExited, "exited", serde_json::json!({ "code": 2 }));
        }
        let by = |handle: &str| {
            let page = list(&eng, &agent_caller(&eng, "site", handle), &[], false);
            // (An agent has no marks: nothing in its list is new to it.)
            assert!(!page.marked && page.unseen == 0 && page.items.iter().all(|i| !i.seen && !i.archived), "{page:?}");
            page.items.into_iter().filter_map(|i| i.by).collect::<Vec<_>>()
        };
        assert_eq!(by("b-1"), vec!["b-2", "b-1"]);
        assert_eq!(by("lead"), vec!["c-1", "b-2", "b-1"]);
    }

    /// Pin `name`'s changes as the pin writer writes them, a minute's at a time: `count`
    /// changes each, `times` times (written straight, as a day of them would be).
    fn pin_written(eng: &Arc<ArmadaEngine>, name: &str, times: usize) {
        let agent = eng.db.get_agent("site", "b-1").unwrap();
        for _ in 0..times {
            let payload = serde_json::json!({ "name": name, "title": name, "count": 1, "first_ms": now_ms() });
            eng.db.append_event("site", Some(&agent.agent_id), Some("b-1"), EventKind::PinChanged, format!("b-1 changed the pin “{name}”"), payload, None).unwrap();
        }
    }

    fn pin(eng: &Arc<ArmadaEngine>, name: &str) {
        set_pin(eng, name).unwrap();
    }

    fn set_pin(eng: &Arc<ArmadaEngine>, name: &str) -> Result<ResponseData, String> {
        let b1 = agent_caller(eng, "site", "b-1");
        ask(
            eng,
            &b1,
            Request::PinSet {
                tree_id: "site".into(),
                name: name.into(),
                title: Some(name.into()),
                view: Some(a_view()),
                data: Some(serde_json::json!({ "n": 0 })),
                owner: None,
                wide: None,
                pictures: None,
                look: false,
                kind: None,
                board: None,
            },
        )
    }

    /// A page says the newest `PINS_NEW_MOST` pins new to the person, two events each at
    /// most, so that one mark (which takes `ACTIVITY_REACH`) marks them all; marked, the
    /// one past them comes on the next page. (Fault: with more pins new than one mark takes,
    /// the Pins tab's mark was refused, `too_many`, and its pins stayed new for good.)
    #[test]
    fn a_pages_new_pins_are_the_newest_one_mark_takes_and_the_rest_come_after() {
        let (eng, _dir) = test_engine();
        site(&eng);
        pin(&eng, "p0");
        let made = eng.db.get_pin("site", "p0").unwrap().unwrap();
        let b1 = Actor { handle: Some("b-1".into()), agent_id: Some(eng.db.get_agent("site", "b-1").unwrap().agent_id), person: None, known: None };
        let most = olo_armada_proto::activity::PINS_NEW_MOST;
        for n in 1..=most {
            let name = format!("p{n}");
            eng.db.save_pin(&olo_armada_proto::PinInfo { name: name.clone(), title: name.clone(), ..made.clone() }).unwrap();
            eng.pin_made("site", &name, &name, &b1);
        }
        pin_written(&eng, &format!("p{most}"), 3);
        let sam = person("sam");
        let page = list(&eng, &sam, &[], false);
        assert_eq!(page.pins_new.len(), most);
        assert!(page.pins_new.iter().all(|p| p.added && p.name != "p0" && p.seqs.len() <= 2), "the newest, each pinned, two events at most");
        let seqs: Vec<u64> = page.pins_new.iter().flat_map(|p| p.seqs.clone()).collect();
        ask(&eng, &sam, Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to: None, unread: None }).expect("one mark takes them");
        let left = list(&eng, &sam, &[], false).pins_new;
        assert_eq!(left.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["p0"], "{left:?}");
    }

    /// A pin's changes in a row are one row, seen or not: seen, it says them all; changed
    /// again, it is new again and says the changes since; seen, all of them again. Made
    /// new again by the person, it is new with them all. The person's own changes are no
    /// news to them; an agent's among them are, whoever changed it last. Seen while its
    /// changes are still counted, it is new again with those after alone.
    #[test]
    fn a_pins_changes_are_one_row_new_again_when_it_changes_after_being_seen() {
        let (eng, _dir) = test_engine();
        site(&eng);
        pin(&eng, "build");
        let b1 = agent_caller(&eng, "site", "b-1");
        let change = |n: u64| ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": n }), merge: false, look: false }).unwrap();
        let kim = person("kim");
        let pins = |eng: &Arc<ArmadaEngine>| list(eng, &kim, &[ActivityKind::Pin], false).items.into_iter().map(|i| (i.line, i.seen, i.count)).collect::<Vec<_>>();
        let see = |eng: &Arc<ArmadaEngine>| {
            let seqs = list(eng, &kim, &[], false).items.into_iter().flat_map(|i| i.seqs).collect();
            ask(eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        };
        let changed = |n: u32| if n == 1 { "b-1 changed the pin “build”".to_owned() } else { format!("b-1 changed the pin “build” {n} times") };
        let pinned = ("b-1 pinned “build”".to_owned(), true, 1);
        change(1);
        see(&eng);
        assert_eq!(pins(&eng), vec![(changed(1), true, 1), pinned.clone()]);
        // (Changed again within the minute: counted, not yet written, and new.)
        change(2);
        change(3);
        assert_eq!(pins(&eng), vec![(changed(2), false, 2), pinned.clone()]);
        // (Written, as the daemon hands itself over: still the one row, still new.)
        eng.write_counted_pin_changes();
        assert_eq!(pins(&eng), vec![(changed(2), false, 2), pinned.clone()]);
        see(&eng);
        assert_eq!(pins(&eng), vec![(changed(3), true, 3), pinned.clone()]);
        // (Written a minute's at a time for an hour: one row.)
        pin_written(&eng, "build", 60);
        assert_eq!(pins(&eng), vec![(changed(60), false, 60), pinned.clone()]);
        // (Made new again by the person: new, with them all.)
        let head = list(&eng, &kim, &[ActivityKind::Pin], false).items[0].seqs.clone();
        ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: head.clone(), seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: head, seen: Some(false), archived: None, counted_to: None, unread: None }).unwrap();
        assert_eq!(pins(&eng), vec![(changed(63), false, 63), pinned]);
        // (The person's own changes are no news to them, written or still counted; an
        // agent's among them are.)
        see(&eng);
        let own = |n: u64| ask(&eng, &kim, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": n }), merge: false, look: false }).unwrap();
        own(10);
        own(11);
        assert!(pins(&eng)[0].1, "{:?}", pins(&eng));
        eng.write_counted_pin_changes();
        assert!(pins(&eng)[0].1, "{:?}", pins(&eng));
        own(12);
        change(13);
        own(14);
        assert!(!pins(&eng)[0].1, "{:?}", pins(&eng));
        eng.write_counted_pin_changes();
        // (Not said to be kim's: one of the two was b-1's.)
        assert_eq!(pins(&eng)[0], ("The pin “build” was changed 2 times, last by kim".to_owned(), false, 2));
        // (Seen while still counted, then changed again: new, with the changes since alone,
        // counted and as written; the apps told once, as each count became news.)
        let pushes = eng.subscribe_push();
        let told = || pushes.try_iter().filter(|p| matches!(p, ServerPush::PinNews { .. })).count();
        change(20);
        change(21);
        assert_eq!(told(), 1);
        see(&eng);
        assert!(pins(&eng)[0].1, "{:?}", pins(&eng));
        change(22);
        change(23);
        assert_eq!(told(), 1);
        assert_eq!(pins(&eng)[0], (changed(2), false, 2));
        eng.write_counted_pin_changes();
        assert_eq!(pins(&eng)[0], (changed(2), false, 2));
        see(&eng);
        // (b-1's two alone, counted or written; the run seen whole, kim's among them.)
        assert_eq!(pins(&eng)[0], ("The pin “build” was changed 72 times, last by b-1".to_owned(), true, 72));
        // (And their own after it, among an agent's, still none: no news. The apps hear of it
        // once all the same, as the row says another's name.)
        change(30);
        change(31);
        see(&eng);
        let _ = told();
        own(32);
        own(33);
        assert_eq!((pins(&eng)[0].1, told()), (true, 1), "{:?}", pins(&eng));
        change(34);
        assert_eq!((pins(&eng)[0].clone(), told()), ((changed(1), false, 1), 1));
    }

    /// A mark says how far the person had seen: a change that comes while it is on its way stays
    /// new, still counted and as it is written, and the apps are told of it again. The page and
    /// the pins say the same of how far that is. (Faults: every change counted by the time the
    /// mark came was taken as seen, one nobody had been shown among them; a pin that says less
    /// than its row, whose mark leaves it new each time.)
    #[test]
    fn a_change_that_comes_while_a_mark_is_on_its_way_stays_new() {
        let (eng, _dir) = test_engine();
        site(&eng);
        pin(&eng, "build");
        let b1 = agent_caller(&eng, "site", "b-1");
        let change = |n: u64| ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": n }), merge: false, look: false }).unwrap();
        let kim = person("kim");
        let page = || list(&eng, &kim, &[ActivityKind::Pin], false);
        let row = || (page().items[0].seen, page().items[0].count);
        let drawn = || match ask(&eng, &kim, Request::PinList { tree_id: "site".into() }).unwrap() {
            ResponseData::Pins(pins) => pins[0].counted_to,
            other => panic!("{other:?}"),
        };
        let mark = |seen_to: Option<u64>| {
            let seqs = page().items.iter().flat_map(|i| i.seqs.clone()).collect();
            let counted_to = seen_to.map(|to| vec![PinCounted { name: "build".into(), to }]);
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to, unread: None }).unwrap();
        };
        change(1);
        let first = drawn();
        assert!(first.is_some() && first == page().items[0].counted_to && first == page().pins_new[0].counted_to, "{first:?}");
        change(2);
        mark(first);
        assert_eq!(row(), (false, 1), "one counted after all they saw was written");
        let second = page().items[0].counted_to;
        assert!(second.is_some() && second == drawn() && second == page().pins_new[0].counted_to, "{second:?}");
        change(3);
        let pushes = eng.subscribe_push();
        mark(second);
        assert_eq!(row(), (false, 1), "one counted after those they saw");
        assert_eq!(pushes.try_iter().filter(|p| matches!(p, ServerPush::PinNews { .. })).count(), 1);
        eng.write_counted_pin_changes();
        assert_eq!(row(), (false, 1), "as it is written");

        // Marked by an app that says nothing of it, all are seen; a mark of theirs that saw less,
        // come after it, takes none of that back.
        change(4);
        change(5);
        change(6);
        mark(None);
        assert!(row().0);
        mark(second);
        assert!(row().0);
    }

    /// Lets go of what a test holds as it goes, where the test fails too.
    struct LetGo<'a>(&'a crate::engine::deliver::AgentHold);

    impl Drop for LetGo<'_> {
        fn drop(&mut self) {
            self.0.let_go();
        }
    }

    /// The pin `build` on a tree, changed by whom a test says, and Kim's marks on what Kim was
    /// shown of it, which come later.
    struct Late {
        eng: Arc<ArmadaEngine>,
        _dir: TestDir,
        n: std::cell::Cell<u64>,
        /// Whether the writer is kept from waking ([`Late::writer_asleep`]).
        asleep: std::cell::Cell<bool>,
    }

    impl Late {
        fn new() -> Late {
            let (eng, dir) = test_engine();
            site(&eng);
            pin(&eng, "build");
            let late = Late { eng, _dir: dir, n: Default::default(), asleep: Default::default() };
            // (Seen pinned: what is new is its changes.)
            late.shown(None)();
            late
        }

        fn change(&self, by: &CallerContext) {
            self.n.set(self.n.get() + 1);
            let data = serde_json::json!({ "n": self.n.get() });
            ask(&self.eng, by, Request::PinData { tree_id: "site".into(), name: "build".into(), data, merge: false, look: false }).unwrap();
        }

        /// The pin given a source by its owner.
        fn source(&self, by: &CallerContext) {
            self.sources(by, self.set(&["true"])).unwrap();
        }

        fn sources(&self, by: &CallerContext, what: SourceAsk) -> Result<ResponseData, String> {
            ask(&self.eng, by, Request::PinSource { expected_created_at: None, expected_set_at: None, tree_id: "site".into(), name: "build".into(), ask: what })
        }

        fn set(&self, command: &[&str]) -> SourceAsk {
            SourceAsk::Set { command: command.iter().map(|&word| word.into()).collect(), cwd: Some(self._dir.to_string_lossy().into_owned()), every_secs: 3600, merge: false, always: false }
        }

        /// The pin as every app is told of it.
        fn pin(&self) -> PinInfo {
            let Ok(ResponseData::Pins(mut pins)) = ask(&self.eng, &person("kim"), Request::PinList { tree_id: "site".into() }) else { panic!("no pins") };
            pins.remove(0)
        }

        /// The row of its changes, where it isn't archived.
        fn changes(&self) -> Option<ActivityItem> {
            self.page().items.into_iter().find(|item| item.line.contains("changed"))
        }

        /// `then`, while the last thing done of the pin can't be read.
        fn unreadable(&self, then: impl FnOnce()) {
            let set = |to: &str, which: &str| self.eng.db.with_conn(|c| c.execute(&format!("UPDATE events SET payload_json = {to} WHERE {which}"), []).unwrap());
            assert_eq!(set("'{' || payload_json", "seq = (SELECT MAX(seq) FROM events WHERE act_key = 'build')"), 1);
            then();
            assert_eq!(set("substr(payload_json, 2)", "payload_json LIKE '{{%'"), 1);
        }

        /// `then`, while the host's disk takes no event that is `which`.
        fn refusing(&self, table: &str, which: &str, then: impl FnOnce()) {
            self.eng.db.with_conn(|c| c.execute_batch(&format!("CREATE TRIGGER full BEFORE INSERT ON {table} WHEN {which} BEGIN SELECT RAISE(ABORT, 'the disk is full'); END")).unwrap());
            then();
            self.eng.db.with_conn(|c| c.execute_batch("DROP TRIGGER full").unwrap());
        }

        fn table(&self, was: &str, now: &str) {
            self.eng.db.with_conn(|c| c.execute_batch(&format!("ALTER TABLE {was} RENAME TO {now}")).unwrap());
        }

        /// `then`, while what is put in `column` of `table`, by an INSERT or an UPDATE (`put`),
        /// can't be read again.
        fn garbled(&self, put: &str, table: &str, column: &str, then: impl FnOnce()) {
            let as_put = |to: &str| format!("UPDATE {table} SET {column} = CAST({column} AS {to})");
            self.eng.db.with_conn(|c| c.execute_batch(&format!("CREATE TRIGGER garbled AFTER {put} ON {table} BEGIN {} WHERE rowid = NEW.rowid; END", as_put("BLOB"))).unwrap());
            then();
            self.eng.db.with_conn(|c| c.execute_batch(&format!("DROP TRIGGER garbled; {}", as_put("TEXT"))).unwrap());
        }

        /// `then`, while the host's projects can't be listed: a pin of another one can't be read.
        fn unlisted(&self, then: impl FnOnce()) {
            self.eng.db.with_conn(|c| c.execute("INSERT INTO pins(tree_id, name, pin_json, created_at) VALUES('shop', 'till', '{', 0)", []).unwrap());
            then();
            self.eng.db.with_conn(|c| c.execute("DELETE FROM pins WHERE tree_id = 'shop'", []).unwrap());
        }

        /// `then`, while another program holds what the host's pins say: each reading of it is
        /// `busy`.
        fn held(&self, then: impl FnOnce()) {
            let path = self._dir.join("held.sqlite");
            let other = rusqlite::Connection::open(&path).unwrap();
            self.eng.db.with_conn(|c| {
                c.execute("ATTACH ?1 AS held", [path.to_string_lossy()]).unwrap();
                // (What a pin says is read there. That there is one is still the host's own: a
                // project's id is made by it, before anything is changed.)
                c.execute_batch("CREATE TABLE held.none(json); CREATE TEMP VIEW pins AS SELECT tree_id, name, (SELECT json FROM held.none) AS pin_json, created_at FROM main.pins").unwrap();
                c.busy_timeout(Duration::ZERO).unwrap();
            });
            other.execute_batch("BEGIN EXCLUSIVE").unwrap();
            assert!(matches!(self.eng.db.list_trees(), Err(crate::db::DbError::Busy)));
            then();
            other.execute_batch("COMMIT").unwrap();
            self.eng.db.with_conn(|c| {
                c.execute_batch("DROP VIEW temp.pins; DETACH held").unwrap();
                c.busy_timeout(Duration::from_secs(5)).unwrap();
            });
        }

        /// What waited of the pins written, and the apps told all that they are to be, as the
        /// minutes the writer waits pass. (How long those are:
        /// [`what_cannot_be_read_is_read_again_in_a_second_then_each_minute`].)
        fn settled(&self) {
            let changes = &self.eng.pin_changes;
            self.eng.write_counted_pin_changes();
            super::super::tests::until("the pin writer has nothing left to do", 75, &|| {
                self.minute_past();
                !changes.writer.load(std::sync::atomic::Ordering::SeqCst)
            });
        }

        /// The minute past that the writer waits to read again what it couldn't.
        fn minute_past(&self) {
            let mut pending = self.eng.pin_changes.pending.lock().unwrap();
            pending.pushed.values_mut().filter(|p| p.unread).for_each(|p| p.at -= PIN_CHANGES_EVERY);
            pending.untold.values_mut().for_each(|owed| owed.due -= PIN_CHANGES_EVERY);
            self.eng.pin_changes.woken.notify_all();
        }

        /// `meanwhile`, before the writer has woken for any of it, but where that wakes it.
        fn writer_asleep(&self, meanwhile: impl FnOnce()) {
            assert!(!self.eng.pin_changes.writer.swap(true, std::sync::atomic::Ordering::SeqCst), "it has something to do already");
            self.asleep.set(true);
            meanwhile();
            self.writer_woken();
        }

        /// The writer wakes for what needs it from here on.
        fn writer_free(&self) {
            if self.asleep.take() {
                self.eng.pin_changes.writer.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }

        fn writer_woken(&self) {
            self.writer_free();
            self.eng.ensure_pin_writer();
        }

        /// Claude Code `handle`, started by nobody, under the lead.
        fn agent(&self, handle: &str) {
            let mut agent = AgentManifest::minimal("site", handle, CliKind::Claude, "/srv/site");
            agent.parent_handle = Some("lead".into());
            assert!(self.eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: agent, start_now: false } }).ok);
        }

        /// `most` comments of Kim's on pin `name`, each kept for the agents `to`.
        fn kept_for(&self, to: &[&str], name: &str, most: usize) {
            self.kept_from(&MessageEnvelope::Human { user: person("kim").user.unwrap(), place: None }, to, name, most);
        }

        fn kept_from(&self, from: &MessageEnvelope, to: &[&str], name: &str, most: usize) {
            for _ in 0..most {
                let id = self.eng.db.pin_comment_add("site", name, "kim", "person", "Which build?", 1).unwrap();
                for &to in to {
                    let for_agent = Some(self.eng.db.get_agent("site", to).unwrap().agent_id);
                    let of = crate::db::EntryOf { comment: Some((id, 0)), for_agent, ..Default::default() };
                    self.eng.db.add_entry_of("site", to, "Which build?", from, false, olo_armada_proto::InboxKind::Message, None, &of).unwrap();
                }
            }
        }

        /// Agent `to` given the first `most` of what is kept for it, together.
        fn given(&self, to: &str, most: usize) {
            Late::give(&self.eng, to, most);
        }

        fn give(eng: &ArmadaEngine, to: &str, most: usize) {
            Late::gave(eng, to, &Late::taken(eng, to, most));
        }

        fn gave(eng: &ArmadaEngine, to: &str, taken: &[olo_armada_proto::InboxItem]) {
            eng.given("site", to, olo_armada_proto::DeliveryRoad::ToolEnd, taken);
        }

        fn taken(eng: &ArmadaEngine, to: &str, most: usize) -> Vec<olo_armada_proto::InboxItem> {
            let left = std::cell::Cell::new(most);
            eng.db.take_kept("site", to, olo_armada_proto::DeliveryRoad::ToolEnd, |_| left.replace(left.get().saturating_sub(1)) > 0).unwrap()
        }

        /// Pin `name`'s thread told as it is now.
        fn tell(eng: &ArmadaEngine, name: &str) {
            eng.thread_told("site", name).unwrap();
        }

        /// `then`, while no comment on a pin can be read.
        fn outage(&self, then: impl FnOnce()) {
            self.table("pin_comments", "away");
            then();
            self.table("away", "pin_comments");
        }

        /// `most` receipts of comments say that they were given.
        fn confirmed(&self, most: usize) {
            let given = || self.eng.db.with_conn(|c| c.query_row("SELECT COUNT(*) FROM pin_comment_receipts WHERE delivered_at IS NOT NULL", [], |r| r.get::<_, i64>(0)).unwrap());
            super::super::tests::until("they are confirmed given", 75, &|| given() == most as i64);
        }

        /// `aside` begun by itself and held as it comes to `held`, till `meanwhile` is done.
        fn as_held(&self, held: &str, aside: impl FnOnce(&ArmadaEngine) + Send, meanwhile: impl FnOnce()) {
            let hold = &self.eng.pin_changes.numbers_hold;
            hold.hold(("site".into(), held.into()));
            std::thread::scope(|scope| {
                let eng = &*self.eng;
                let aside = scope.spawn(move || aside(eng));
                // (A failure waits for `aside` to end too.)
                let let_go = LetGo(hold);
                assert!(hold.reached(75), "never came to {held}");
                meanwhile();
                drop(let_go);
                aside.join().unwrap();
            });
        }

        /// `aside` begun by itself while a pin is being written, and `meanwhile` done once
        /// `confirmed` comments in all are given.
        fn as_written(&self, confirmed: usize, aside: impl FnOnce(&ArmadaEngine) + Send, meanwhile: impl FnOnce()) {
            std::thread::scope(|scope| {
                let writing = self.eng.pin_writes.lock().unwrap();
                let eng = &*self.eng;
                let aside = scope.spawn(move || aside(eng));
                self.confirmed(confirmed);
                meanwhile();
                drop(writing);
                aside.join().unwrap();
            });
        }

        /// The pins whose threads are owed, and how much else is remembered of what was told.
        fn remembered(&self) -> (Vec<String>, usize) {
            let pending = self.eng.pin_changes.pending.lock().unwrap();
            let mut owed: Vec<String> = pending.untold.keys().filter_map(|what| if let Untold::Thread(_, name) = what { Some(name.clone()) } else { None }).collect();
            owed.sort();
            (owed, pending.told.len() + pending.under_way.len())
        }

        /// When `what` is read again (`now`: from now on, then).
        fn due(&self, what: &Untold, now: Option<Instant>) -> Option<Instant> {
            let mut pending = self.eng.pin_changes.pending.lock().unwrap();
            let owed = pending.untold.get_mut(what)?;
            owed.due = now.unwrap_or(owed.due);
            Some(owed.due)
        }

        /// Kim has read pin `name`'s thread.
        fn seen(&self, name: &str) {
            ask(&self.eng, &person("kim"), Request::PinComment { tree_id: "site".into(), name: name.into(), ask: PinCommentAsk::Read { to: None } }).unwrap();
        }

        /// The threads told in `pushes`, in turn: each one's pin, and how many of its receipts say
        /// delivered.
        fn threads(pushes: &std::sync::mpsc::Receiver<ServerPush>) -> Vec<(String, usize)> {
            let given = |thread: &PinThreadFull| thread.comments.iter().flat_map(|comment| &comment.receipts).filter(|r| r.state == ReceiptState::Delivered).count();
            pushes.try_iter().filter_map(|push| if let ServerPush::PinCommentsUpdated { name, thread, .. } = push { Some((name, thread.as_ref().map_or(0, given))) } else { None }).collect()
        }

        /// A comment of Kim's on pin `name`, kept and refused: it can't be read back.
        fn comment_refused(&self, name: &str) {
            let ask_of = Request::PinComment { tree_id: "site".into(), name: name.into(), ask: PinCommentAsk::Add { text: "Which build?".into() } };
            let why = ask(&self.eng, &person("kim"), ask_of).unwrap_err();
            assert!(why.contains("db_error"), "{why}");
        }

        /// What was done of the pin, as it is kept, and each one's number.
        fn done(&self) -> Vec<(EventKind, Option<u64>)> {
            let kinds = [EventKind::PinAdded, EventKind::PinChanged, EventKind::PinRemoved, EventKind::PinSourceSet, EventKind::PinSourceOff];
            self.eng.db.list_events_since("site", 0, &kinds, 100).unwrap().iter().map(|e| (e.kind, e.payload["counted_to"].as_u64())).collect()
        }

        /// The daemon stopped, what it had counted not written, and started again.
        fn restarted(self) -> Late {
            let Late { eng, _dir: dir, n, .. } = self;
            super::super::tests::ended(eng);
            let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
            Late { eng, _dir: dir, n, asleep: Default::default() }
        }

        fn page(&self) -> ActivityPage {
            list(&self.eng, &person("kim"), &[ActivityKind::Pin], false)
        }

        /// Whether the row of its changes is seen, and how many it says.
        fn row(&self) -> (bool, u32) {
            let row = &self.page().items[0];
            (row.seen, row.count)
        }

        /// The mark an app of Kim's puts on the row as it shows it now, sent as that is called:
        /// seen, or archived.
        fn shown(&self, archived: Option<bool>) -> impl Fn() + '_ {
            let row = self.page().items.remove(0);
            let counted_to = Some(row.counted_to.map(|to| PinCounted { name: "build".into(), to }).into_iter().collect::<Vec<_>>());
            move || {
                let mark = Request::ActivityMark { tree_id: "site".into(), seqs: row.seqs.clone(), seen: Some(true), archived, counted_to: counted_to.clone(), unread: None };
                ask(&self.eng, &person("kim"), mark).unwrap();
            }
        }
    }

    /// What a person changes themselves while their mark on another's change is on its way is no
    /// news to them, still counted, as it is written, or written before the mark came. Another's
    /// after it is. (Faults: their own change was news to them, the mark having stopped at the
    /// other's before it; or, taken with their own, one by another that nobody was shown.)
    #[test]
    fn a_late_mark_takes_the_persons_own_changes_after_it_and_no_others() {
        let (kim, sam) = (person("kim"), person("sam"));
        for written_first in [false, true] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            at.change(&b1);
            at.change(&b1);
            let mark = at.shown(None);
            at.change(&kim);
            at.change(&kim);
            assert!(!at.row().0, "b-1's is new till the mark comes");
            if written_first {
                at.eng.write_counted_pin_changes();
            }
            mark();
            assert!(at.row().0, "their own two are news to Kim (written first: {written_first})");
            at.eng.write_counted_pin_changes();
            assert!(at.row().0, "their own two are news to Kim, written (written first: {written_first})");
            at.change(&b1);
            assert_eq!(at.row(), (false, 1), "b-1's next");
        }
        for by_sam in [false, true] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            let other = if by_sam { sam.clone() } else { b1.clone() };
            at.change(&b1);
            at.change(&b1);
            let mark = at.shown(None);
            at.change(&kim);
            at.change(&other);
            at.change(&kim);
            mark();
            assert_eq!(at.row(), (false, 2), "the other's, which Kim wasn't shown, and Kim's after it");
            at.eng.write_counted_pin_changes();
            assert_eq!(at.row(), (false, 2), "the same as they are written");
        }
    }

    /// A row archived as it stood, nothing counted on it, stays archived where the person changes
    /// the pin themselves while that is on its way: still counted, or written before it came, and
    /// where an older build wrote the row, whose change has no number. (Fault: written first, it
    /// was back in the list they had archived it from.)
    #[test]
    fn a_row_archived_as_the_person_changes_its_pin_stays_archived() {
        for (written_first, older) in [(false, false), (true, false), (false, true), (true, true)] {
            let at = Late::new();
            at.change(&agent_caller(&at.eng, "site", "b-1"));
            if older {
                at.eng.db.with_conn(|c| c.execute("UPDATE events SET payload_json = json_remove(payload_json, '$.counted_to')", []).unwrap());
                *at.eng.pin_changes.pending.lock().unwrap() = Waiting::default();
            }
            let archive = at.shown(Some(true));
            at.change(&person("kim"));
            if written_first {
                at.eng.write_counted_pin_changes();
            }
            archive();
            for _ in 0..2 {
                let page = at.page();
                assert!(page.pins_new.is_empty() && !page.items.iter().any(|i| i.line.contains("changed")), "(written first: {written_first}, older: {older}) {:?}", page.items);
                at.eng.write_counted_pin_changes();
            }
        }
    }

    /// A mark from a pin as the board still shows it, sent with what the list says is new of it by
    /// then, leaves new what isn't shown yet: a change written since, or the pin made again by
    /// that name, given a source or not, or a change or a source after the project's retention took
    /// all that was done of the pin before. (Faults: the event was named, so it was seen, by
    /// someone nobody had shown it; and so was the new pin, by the source set on it, with the
    /// number of a pin nothing was done of or with one, and a change numbered again from the run's
    /// first.)
    #[test]
    fn a_mark_from_a_pin_drawn_before_leaves_what_came_since_new() {
        for (made_again, source, swept) in [(false, false, false), (true, false, false), (true, true, false), (false, false, true), (true, true, true)] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            at.change(&b1);
            let ResponseData::Pins(drawn) = ask(&at.eng, &person("kim"), Request::PinList { tree_id: "site".into() }).unwrap() else { panic!("no pins") };
            // (The next is the first of its minute: written at once.)
            at.eng.write_counted_pin_changes();
            if made_again {
                ask(&at.eng, &b1, Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
                pin(&at.eng, "build");
            }
            if swept {
                at.eng.db.purge_retention("site", i64::MAX).unwrap();
            }
            if !made_again {
                at.change(&b1);
            }
            if source {
                at.source(&b1);
            }
            let new = at.page().pins_new.remove(0);
            assert!(new.counted_to > drawn[0].counted_to, "its app can't tell that it is behind: {new:?}");
            let mark = |to: Option<u64>| {
                let counted_to = Some(vec![PinCounted { name: "build".into(), to: to.unwrap() }]);
                ask(&at.eng, &person("kim"), Request::ActivityMark { tree_id: "site".into(), seqs: new.seqs.clone(), seen: Some(true), archived: None, counted_to, unread: None }).unwrap();
            };
            mark(drawn[0].counted_to);
            let page = at.page();
            let when = format!("made again: {made_again}, its source set: {source}, those before swept: {swept}");
            assert_eq!(page.pins_new.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["build"], "{when}");
            assert_eq!((page.items[0].seen, page.items[0].count), (false, 1), "{when}");
            mark(new.counted_to);
            assert!(at.page().pins_new.is_empty(), "{when}");
        }
    }

    /// A mark of a pin's changes goes no further than that pin: removed, and made again by its
    /// name while the mark was on its way, the new one's are new, whatever the clock says of
    /// them. (Fault: with the clock set back between the two, or changes counted ahead of it, the
    /// new pin's changes came seen.)
    #[test]
    fn a_mark_of_a_pin_takes_none_of_the_one_made_again_by_its_name() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.change(&b1);
        let row = at.page().items.remove(0);
        // (As far as the mark says its person was shown: well past the numbers to come.)
        let to = row.counted_to.unwrap() + 100;
        ask(&at.eng, &b1, Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
        pin(&at.eng, "build");
        at.change(&b1);
        let mark =
            Request::ActivityMark { tree_id: "site".into(), seqs: row.seqs, seen: Some(true), archived: Some(true), counted_to: Some(vec![PinCounted { name: "build".into(), to }]), unread: None };
        ask(&at.eng, &person("kim"), mark).unwrap();
        let page = at.page();
        assert_eq!((page.items[0].line.as_str(), page.items[0].seen, page.items[0].archived), ("b-1 changed the pin “build”", false, false));
    }

    /// A mark on a pin's changes goes no further than the pin being given a source, which ends
    /// the row they are on: what the person changed themselves since is a row of its own, as they
    /// left it, counted or written as the mark comes. (Fault: still counted then, it was archived
    /// with the row before the source.)
    #[test]
    fn a_mark_goes_no_further_than_a_pins_source_being_set() {
        for written_first in [false, true] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            at.change(&b1);
            let archive = at.shown(Some(true));
            at.source(&b1);
            at.change(&person("kim"));
            if written_first {
                at.eng.write_counted_pin_changes();
            }
            archive();
            at.eng.write_counted_pin_changes();
            let changed: Vec<String> = at.page().items.into_iter().map(|i| i.line).filter(|line| line.contains("changed")).collect();
            assert_eq!(changed, ["kim changed the pin “build”"], "written first: {written_first}");
        }
    }

    /// A mark takes none of what changed after the daemon ended without writing what it had
    /// counted, though it says its person was shown that: what comes after is numbered past it,
    /// even where the daemon couldn't count its own start as it came. (Faults: with the clock
    /// behind the pin's last number, or the start not counted, the next change had the lost one's
    /// number, and came seen.)
    #[test]
    fn a_mark_from_before_a_restart_takes_no_change_after_it() {
        for uncounted in [false, true] {
            let (at, sam) = (Late::new(), person("sam"));
            // (An hour ahead of the clock, and read again as the daemon starts.)
            at.eng.db.with_conn(|c| {
                c.execute("UPDATE events SET payload_json = json_set(payload_json, '$.counted_to', json_extract(payload_json, '$.counted_to') + 3600000) WHERE act = 'pin'", []).unwrap()
            });
            let at = at.restarted();
            at.change(&sam);
            at.change(&sam);
            let row = at.page().items.remove(0);
            assert_eq!(row.count, 2);
            let at = at.restarted();
            if uncounted {
                at.refusing("daemon_meta", "NEW.key = 'pin_number_runs'", || at.change(&sam));
                at.eng.write_counted_pin_changes();
            } else {
                at.change(&sam);
            }
            let mark = Request::ActivityMark {
                tree_id: "site".into(),
                seqs: row.seqs,
                seen: Some(true),
                archived: None,
                counted_to: Some(vec![PinCounted { name: "build".into(), to: row.counted_to.unwrap() }]),
                unread: None,
            };
            ask(&at.eng, &person("kim"), mark).unwrap();
            assert_eq!(at.row(), (false, 1), "its start not counted at once: {uncounted}");
        }
    }

    /// What was done of a pin that its host couldn't write is written later, whole, in its order,
    /// each app told once, with the marks people had put on it. (Faults: changes counted, and who
    /// had seen them, gone for good while the source set after them was told; the source not
    /// told, and the changes on both sides of it one row.)
    #[test]
    fn what_of_a_pin_isnt_written_at_once_is_later_in_its_order() {
        for refused in ["pin_changed", "pin"] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            let pushes = at.eng.subscribe_push();
            at.change(&b1);
            at.change(&b1);
            at.shown(None)();
            at.refusing("events", "NEW.act = 'pin_changed'", || at.eng.write_counted_pin_changes());
            at.eng.write_counted_pin_changes();
            assert_eq!(at.row(), (true, 2), "seen while they were counted");
            at.change(&b1);
            at.change(&b1);
            at.refusing("events", &format!("NEW.act = '{refused}'"), || at.source(&b1));
            at.change(&b1);
            let done = at.done();
            let kinds: Vec<EventKind> = done.iter().map(|(kind, _)| *kind).collect();
            use EventKind::{PinAdded, PinChanged, PinSourceSet};
            assert_eq!(kinds, [PinAdded, PinChanged, PinChanged, PinChanged, PinChanged, PinSourceSet, PinChanged], "refused: {refused}");
            let numbers: Vec<u64> = done.iter().map(|(_, number)| number.unwrap()).collect();
            assert!(numbers[..5].is_sorted_by(|a, b| a < b) && numbers[4] == numbers[5] && numbers[5] < numbers[6], "refused: {refused}: {numbers:?}");
            let told: Vec<EventKind> = pushes.try_iter().filter_map(|p| if let ServerPush::Event(e) = p { Some(e.kind) } else { None }).filter(|kind| kinds.contains(kind)).collect();
            assert_eq!(told, kinds[1..], "refused: {refused}");
            assert_eq!(at.row(), (false, 1), "refused: {refused}");
        }
    }

    /// What a person marks of changes that couldn't be written is theirs once they are: read,
    /// archived, or taken out of the archive again. (Fault: the source set after them, which
    /// couldn't be written either, took them off their row: they were gone from the list, and
    /// kept as new, or as archived still.)
    #[test]
    fn a_mark_on_changes_that_couldnt_be_written_is_kept_with_them() {
        for marked in ["read", "archived", "taken out"] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            at.change(&b1);
            at.shown(None)();
            at.change(&b1);
            at.change(&b1);
            let (read, archive, take_out) = (at.shown(None), at.shown(Some(true)), at.shown(Some(false)));
            if marked == "taken out" {
                archive();
            }
            at.refusing("events", "NEW.act = 'pin'", || at.source(&b1));
            assert_eq!(at.changes().is_some_and(|row| (row.seen, row.count) == (false, 2)), marked != "taken out", "{marked}");
            match marked {
                "read" => read(),
                "archived" => archive(),
                _ => take_out(),
            }
            assert_eq!(at.changes().map(|row| row.seen), (marked != "archived").then_some(true), "{marked}, waiting");
            at.eng.write_counted_pin_changes();
            let kept = at.eng.db.activity_by_keys("site", "kim", act::PIN_CHANGED, &["build"]).unwrap().remove(0);
            assert_eq!((kept.seen, kept.archived), (true, marked == "archived"), "{marked}, written");
        }
    }

    /// What a pin shows is said with a number that is its own though nothing of it is written yet:
    /// a person shown it then has seen it. (Fault: with its source taken off before the change, its
    /// number was that of the pin before both, and what they had been shown came new.)
    #[test]
    fn a_pin_shown_before_its_changes_are_written_is_seen_as_it_was_shown() {
        let at = Late::new();
        at.source(&agent_caller(&at.eng, "site", "b-1"));
        let at = at.restarted();
        let given = Request::PinSet {
            tree_id: "site".into(),
            name: "build".into(),
            title: None,
            view: None,
            data: Some(serde_json::json!({ "n": 7 })),
            owner: Some("b-2".into()),
            wide: None,
            pictures: None,
            look: false,
            kind: None,
            board: None,
        };
        at.refusing("events", "NEW.act = 'pin'", || _ = ask(&at.eng, &person("sam"), given).unwrap());
        let shown = at.pin();
        assert_eq!((shown.owner.as_str(), &shown.data), ("b-2", &serde_json::json!({ "n": 7 })));
        at.eng.write_counted_pin_changes();
        let seqs = at.changes().unwrap().seqs;
        let counted_to = Some(vec![PinCounted { name: "build".into(), to: shown.counted_to.unwrap() }]);
        ask(&at.eng, &person("kim"), Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to, unread: None }).unwrap();
        assert!(at.changes().unwrap().seen, "{:?}, shown to {:?}", at.done(), shown.counted_to);
    }

    /// The first change after a pin was made, or given a source, is told at once, though that
    /// was written late. (Fault: it was counted for a minute, on no row that anyone was shown.)
    #[test]
    fn the_first_change_after_what_was_written_late_is_told_at_once() {
        for made in [false, true] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            if made {
                ask(&at.eng, &b1, Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
            }
            at.refusing("events", "NEW.act = 'pin'", || if made { pin(&at.eng, "build") } else { at.source(&b1) });
            at.eng.write_due_pin_changes(Instant::now() + PIN_CHANGES_EVERY);
            at.change(&b1);
            let done = at.done();
            assert_eq!(done.last().map(|(kind, _)| *kind), Some(EventKind::PinChanged), "made: {made}: {done:?}");
        }
    }

    /// While what was done of a pin can't be written, nothing more is done of it: each request
    /// says why, a run of its source is let go, and what waits is what waited. Once it can be,
    /// all of it is told, and the pin goes on. (Fault: every request and run was taken, and
    /// waited too, all of them made again for each one more.)
    #[test]
    fn a_pin_whose_changes_cant_be_written_takes_no_more() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.sources(&b1, at.set(&["echo", "{\"n\": 9}"])).unwrap();
        at.refusing("events", "NEW.act LIKE 'pin%'", || {
            at.change(&b1);
            let was = at.pin();
            assert_eq!(was.data, serde_json::json!({ "n": 1 }));
            at.sources(&b1, SourceAsk::Run).unwrap();
            let (tree_id, name) = ("site".to_owned(), "build".to_owned());
            let set = |name: &str| Request::PinSet {
                tree_id: tree_id.clone(),
                name: name.into(),
                title: Some("Ship".into()),
                view: None,
                data: None,
                owner: None,
                wide: None,
                pictures: None,
                look: false,
                kind: None,
                board: None,
            };
            let refused = [
                set("build"),
                set(" build "),
                Request::PinData { tree_id: tree_id.clone(), name: name.clone(), data: serde_json::json!({ "n": 2 }), merge: false, look: false },
                Request::PinSource { expected_created_at: None, expected_set_at: None, tree_id: tree_id.clone(), name: name.clone(), ask: at.set(&["true"]) },
                Request::PinSource { expected_created_at: None, expected_set_at: None, tree_id: tree_id.clone(), name: name.clone(), ask: SourceAsk::Pause },
                Request::PinSource { expected_created_at: None, expected_set_at: None, tree_id: tree_id.clone(), name: name.clone(), ask: SourceAsk::Off },
                Request::PinRemove { tree_id, name },
            ];
            for request in refused {
                let what = format!("{request:?}");
                let why = ask(&at.eng, &b1, request).unwrap_err();
                assert!(why.contains("db_error") && why.contains("the disk is full"), "{what}: {why}");
            }
            let now = at.pin();
            assert_eq!((&now.title, &now.data, &now.source, now.counted_to), (&was.title, &was.data, &was.source, was.counted_to));
        });
        at.change(&b1);
        use EventKind::{PinAdded, PinChanged, PinSourceSet};
        at.eng.write_counted_pin_changes();
        assert_eq!(at.done().iter().map(|(kind, _)| *kind).collect::<Vec<_>>(), [PinAdded, PinSourceSet, PinChanged, PinChanged]);
        assert_eq!(at.pin().data, serde_json::json!({ "n": 2 }));
    }

    /// A project's apps are never told that it has no pins, or no bands, since they couldn't be
    /// read: they are told of them once they can be. (Fault: a source's run, and its owner
    /// removed, showed every app an empty board, which let go of what each kept of its pins; and
    /// a change of a pin, one with no bands.)
    #[test]
    fn pins_that_cant_be_read_are_told_of_once_they_can_be() {
        for what in ["ran", "owner removed", "changed"] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            at.sources(&b1, at.set(&["echo", "{\"n\": 9}"])).unwrap();
            at.eng.db.pin_band_add("site", PinBand { name: "This Week".into(), folded: false, folded_by: Default::default() }, 0).unwrap();
            // (Pushed longer ago than a second: the next is made at once.)
            at.eng.pin_changes.pending.lock().unwrap().pushed.clear();
            let pushes = at.eng.subscribe_push();
            match what {
                "ran" => at.unreadable(|| assert!(at.sources(&b1, SourceAsk::Run).is_err())),
                "owner removed" => at.unreadable(|| {
                    ask(&at.eng, &CallerContext::operator(), Request::AgentPrune { tree_id: "site".into(), handle: "b-1".into(), agent_id: None }).unwrap();
                }),
                _ => {
                    at.table("pin_bands", "away");
                    at.change(&b1);
                    at.table("away", "pin_bands");
                }
            }
            // (Its minute past.)
            if let Some(p) = at.eng.pin_changes.pending.lock().unwrap().pushed.get_mut("site") {
                p.at -= PIN_CHANGES_EVERY;
            }
            at.eng.ensure_pin_writer();
            let (pins, bands) = loop {
                if let ServerPush::PinsUpdated { pins, bands, .. } = pushes.recv_timeout(Duration::from_secs(75)).expect("the pins, told") {
                    break (pins, bands);
                }
            };
            let told: Vec<_> = pins.iter().map(|pin| (pin.data["n"].as_u64().unwrap(), pin.source.is_some())).collect();
            let as_kept = match what {
                "ran" => (9, true),
                "owner removed" => (0, false),
                _ => (1, true),
            };
            assert_eq!((told, bands.len()), (vec![as_kept], 1), "{what}");
        }
    }

    #[test]
    fn a_damaged_pin_cannot_be_replaced_or_dropped_from_the_board() {
        let at = Late::new();
        pin(&at.eng, "notes");
        at.settled();
        at.eng.db.pin_band_add("site", PinBand { name: "Today".into(), folded: false, folded_by: Default::default() }, 0).unwrap();
        let mut build = at.eng.db.get_pin("site", "build").unwrap().unwrap();
        build.band = Some("Today".into());
        at.eng.db.save_pin(&build).unwrap();
        let kim = person("kim");
        let db = rusqlite::Connection::open(at.eng.db.path()).unwrap();
        let read = || db.query_row("SELECT pin_json FROM pins WHERE tree_id = 'site' AND name = 'build'", [], |row| row.get::<_, String>(0)).unwrap();
        let put = |data: &str| assert_eq!(db.execute("UPDATE pins SET pin_json = ?1 WHERE tree_id = 'site' AND name = 'build'", [data]).unwrap(), 1);
        let original = read();
        let pushes = at.eng.subscribe_push();
        at.writer_asleep(|| {
            put("{}");
            let list = ask(&at.eng, &kim, Request::PinList { tree_id: "site".into() });
            let told = at.eng.pins_told("site");
            let rename = ask(&at.eng, &kim, Request::PinBands { tree_id: "site".into(), ask: PinBandAsk::Rename { name: "Today".into(), to: "Yesterday".into() } });
            let fold = ask(&at.eng, &kim, Request::PinFold { tree_id: "site".into(), names: vec![], fold: Some(true), ids: vec![], mine: false, bands: vec![] });
            let change = set_pin(&at.eng, "build");
            assert_eq!(at.eng.db.pin_bands("site").unwrap()[0].name, "Today");
            assert!(!at.eng.db.get_pin("site", "notes").unwrap().unwrap().is_folded_for(None));
            assert_eq!(read(), "{}", "PinSet overwrote a pin that the daemon could not read");
            for answer in [rename, fold, change, list] {
                assert!(answer.unwrap_err().contains("db_error"));
            }
            assert!(told.is_err());
            put(&original);
        });
        at.settled();
        let mut boards = pushes.try_iter().filter_map(|push| match push {
            ServerPush::PinsUpdated { pins, .. } => Some(pins),
            _ => None,
        });
        let mut names: Vec<_> = boards.next().expect("the repaired board was never sent").into_iter().map(|pin| pin.name).collect();
        names.sort();
        assert_eq!(names, ["build", "notes"]);
        assert!(boards.next().is_none());
    }

    /// What is done of a project's pins is told to its apps, whatever couldn't be read or saved
    /// after it: right after another push too, the last they are told is what is kept. (Faults: a
    /// band renamed, one pin of two folded, a comment and a press were saved and refused, and told
    /// to nobody till something else changed.) And whoever asked for it is told that it was made,
    /// where it was. (Fault: a press said not to have changed anything was made again, and its
    /// agent told twice.)
    #[test]
    fn what_was_saved_is_told_whatever_failed_after_it() {
        let (site, build, notes) = (|| "site".to_owned(), || "build".to_owned(), || "notes".to_owned());
        let remove = || Request::PinRemove { tree_id: site(), name: notes() };
        let band = || Request::PinBands { tree_id: site(), ask: PinBandAsk::Rename { name: "This Week".into(), to: "Last Week".into() } };
        let fold = |mine: bool| Request::PinFold { tree_id: site(), names: vec![build(), notes()], fold: Some(true), ids: Vec::new(), mine, bands: Vec::new() };
        let comment = || Request::PinComment { tree_id: site(), name: build(), ask: PinCommentAsk::Add { text: "Which build?".into() } };
        let press = || Request::PinAction {
            owner_id: None,
            expected_created_at: None,
            tree_id: site(),
            name: build(),
            action: "go".into(),
            values: serde_json::Value::Null,
            attached: None,
            grid: None,
            ticked: None,
        };
        let kim = person("kim");
        let refused = |at: &Late, request: Request, made: bool| {
            let why = ask(&at.eng, &kim, request).unwrap_err();
            assert_eq!((why.contains("db_error"), why.contains("The change was made")), (true, made), "{why}");
        };
        let folded = |at: &Late, for_kim: usize| {
            let kept = at.eng.db.list_pins("site").unwrap();
            let (one, all) = (kept.iter().filter(|pin| pin.is_folded_for(Some("kim"))).count(), kept.iter().filter(|pin| pin.is_folded_for(None)).count());
            assert_eq!((one, all), (for_kim, 0), "folded for Kim, and for everyone");
        };
        type Failing<'a> = &'a dyn Fn(&Late);
        let cases: [(&str, Failing); 8] = [
            ("removed, the pins not read", &|at| at.unreadable(|| refused(at, remove(), true))),
            ("removed, the bands not read", &|at| {
                at.table("pin_bands", "away");
                ask(&at.eng, &kim, remove()).unwrap();
                at.table("away", "pin_bands");
            }),
            ("a band's name, the pins not read", &|at| at.unreadable(|| refused(at, band(), true))),
            ("a band's name, not read back", &|at| {
                at.garbled("UPDATE", "pin_bands", "name", || refused(at, band(), false));
                assert_eq!(at.eng.db.pin_bands("site").unwrap()[0].name, "This Week");
            }),
            ("folded for one person, the second pin's not saved", &|at| {
                at.refusing("pin_person_folds", "(SELECT COUNT(*) FROM pin_person_folds) = 1", || refused(at, fold(true), false));
                folded(at, 0);
            }),
            ("folded for everyone, the second pin's not saved", &|at| {
                at.refusing("pins", "(SELECT COUNT(*) FROM pins WHERE pin_json LIKE '%\"folds\":{%') = 1", || refused(at, fold(false), false));
                folded(at, 0);
            }),
            ("a comment, its thread not read", &|at| at.garbled("INSERT", "pin_comments", "body", || refused(at, comment(), true))),
            ("a press, what became of it not saved", &|at| at.refusing("pins", "NEW.pin_json LIKE '%\"failed\":%' OR NEW.pin_json LIKE '%\"receipt\":%'", || refused(at, press(), true))),
        ];
        for (what, failing) in cases {
            let at = Late::new();
            pin(&at.eng, "notes");
            at.eng.db.pin_band_add("site", PinBand { name: "This Week".into(), folded: false, folded_by: Default::default() }, 0).unwrap();
            let pushes = at.eng.subscribe_push();
            at.settled();
            // (Told just now, and none owed: the next is held for its second.)
            at.eng.pin_changes.pending.lock().unwrap().pushed.clear();
            at.change(&agent_caller(&at.eng, "site", "b-1"));
            failing(&at);
            at.settled();
            let (mut told, mut said) = (None, None);
            for push in pushes.try_iter() {
                match push {
                    ServerPush::PinsUpdated { pins, bands, .. } => told = Some((pins, bands)),
                    ServerPush::PinCommentsUpdated { thread, .. } => said = thread,
                    _ => {}
                }
            }
            let Ok(ResponseData::Pins(pins)) = ask(&at.eng, &kim, Request::PinList { tree_id: site() }) else { panic!("no pins") };
            let Ok(ResponseData::PinComments(kept)) = ask(&at.eng, &kim, Request::PinComments { tree_id: site(), name: None, which: Default::default() }) else { panic!("no threads") };
            assert_eq!(told.unwrap(), (pins, at.eng.db.pin_bands("site").unwrap()), "{what}");
            assert_eq!(said.map(|thread| thread.comments), kept.threads.into_iter().next().map(|thread| thread.comments), "{what}");
        }
    }

    /// A comment whose thread can't be read as it is kept is told to every app once it can be,
    /// though the project's pins are told at once in the same request, and though the threads of
    /// others still can't be read. (Faults: the pins' push took the thread for told too; and the
    /// first that couldn't be read kept those after it from every app, for as long.)
    #[test]
    fn a_thread_is_told_once_it_can_be_read_whatever_else_is() {
        let at = Late::new();
        let names: Vec<String> = (0..10).map(|n| format!("p-{n}")).collect();
        names.iter().for_each(|name| pin(&at.eng, name));
        at.settled();
        let pushes = at.eng.subscribe_push();
        let told = std::cell::RefCell::new(std::collections::BTreeSet::new());
        let all_told = |all: &[&String]| {
            told.borrow_mut().extend(pushes.try_iter().filter_map(|push| if let ServerPush::PinCommentsUpdated { name, .. } = push { Some(name) } else { None }));
            all.iter().all(|name| told.borrow().contains(*name))
        };

        // (Nothing told of the project in the last second.)
        at.eng.pin_changes.pending.lock().unwrap().pushed.clear();
        at.writer_asleep(|| at.garbled("INSERT", "pin_comments", "body", || at.comment_refused("build")));
        at.settled();
        assert!(all_told(&[&"build".to_owned()]), "the pins told at once in the same request");

        let (healed, still): (Vec<&String>, Vec<&String>) = names.iter().partition(|name| name.ends_with(['0', '2', '4', '6', '8']));
        at.garbled("INSERT", "pin_comments", "body", || {
            names.iter().for_each(|name| at.comment_refused(name));
            // (What the board says of `still`'s threads can't be read either, before `healed`'s
            // can be: the writer reads them all from then on.)
            let cast = |table: &str, column: &str, to: &str, pins: &[&String]| {
                let pins = pins.iter().map(|name| format!("'{name}'")).collect::<Vec<_>>().join(", ");
                assert_eq!(at.eng.db.with_conn(|c| c.execute(&format!("UPDATE {table} SET {column} = CAST({column} AS {to}) WHERE pin IN ({pins})"), []).unwrap()), 5, "{table}");
            };
            for name in &still {
                at.eng.db.pin_thread_seen("site", name, &olo_armada_proto::pin_board::Reader::Person("kim".into()), 1).unwrap();
                at.eng.db.pin_thread_resolve("site", name, Some(("kim", 1))).unwrap();
            }
            let summed = [("pin_comments", "author"), ("pin_comment_seen", "reader"), ("pin_threads", "resolved_by")];
            summed.iter().for_each(|(table, column)| cast(table, column, "BLOB", &still));
            cast("pin_comments", "body", "TEXT", &healed);
            super::super::tests::until("those that can be read told", 75, &|| {
                at.minute_past();
                all_told(&healed)
            });
            assert!(still.iter().all(|name| !told.borrow().contains(*name)), "{told:?}");
            summed.iter().for_each(|(table, column)| cast(table, column, "TEXT", &still));
        });
        at.settled();
        assert!(all_told(&still), "{told:?}");
    }

    /// A thread that couldn't be read is told once as it is by then: not again by the writer
    /// where another comment told it first, as it woke for it too or before it was known not to
    /// have been read, nor where its pin was removed with it; and again where one more that
    /// couldn't be read was kept while it was being read. (Faults: every app was told the same a
    /// minute after, and drew its board again for nothing; the last comment was told to nobody.)
    #[test]
    fn a_thread_told_since_it_could_not_be_read_is_owed_no_more() {
        let cases = [
            ("told by the next", vec![Some(2)]),
            ("told as the writer woke", vec![Some(2)]),
            ("told before it was known not to be read", vec![Some(2)]),
            ("its pin removed", vec![None]),
            ("one more kept as it was read", vec![Some(1), Some(2)]),
        ];
        for (what, all) in cases {
            let at = Late::new();
            at.settled();
            let pushes = at.eng.subscribe_push();
            let refused = || at.garbled("INSERT", "pin_comments", "body", || at.comment_refused("build"));
            let aside = |request: Request| {
                let eng = at.eng.clone();
                std::thread::spawn(move || ask(&eng, &person("kim"), request).is_ok())
            };
            let the_next = || {
                let ask_of = Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: PinCommentAsk::Add { text: "The last one.".into() } };
                ask(&at.eng, &person("kim"), ask_of).unwrap();
            };
            let hold = &at.eng.pin_changes.numbers_hold;
            at.writer_asleep(|| {
                if what == "told before it was known not to be read" {
                    let thread = Untold::Thread("site".into(), "build".into());
                    hold.hold((thread.to_string(), "failed".into()));
                    let mut first = None;
                    at.garbled("INSERT", "pin_comments", "body", || {
                        first = Some(aside(Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: PinCommentAsk::Add { text: "Which build?".into() } }));
                        assert!(hold.reached(75), "never read");
                    });
                    the_next();
                    hold.let_go();
                    assert!(!first.unwrap().join().unwrap(), "its thread was read");
                    return;
                }
                refused();
                if what == "its pin removed" {
                    ask(&at.eng, &person("kim"), Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
                } else if what == "told as the writer woke" {
                    hold.hold((Untold::Thread("site".into(), "build".into()).to_string(), "owed".into()));
                    at.minute_past();
                } else if what == "told by the next" {
                    the_next();
                } else {
                    hold.hold(("site".into(), "thread".into()));
                    let told = std::thread::spawn({
                        let eng = at.eng.clone();
                        move || _ = eng.thread_told("site", "build").unwrap()
                    });
                    assert!(hold.reached(75), "never read");
                    refused();
                    hold.let_go();
                    told.join().unwrap();
                }
            });
            if what == "told as the writer woke" {
                assert!(hold.reached(75), "the writer never woke");
                the_next();
                hold.let_go();
            }
            at.settled();
            let told: Vec<Option<usize>> =
                pushes.try_iter().filter_map(|push| if let ServerPush::PinCommentsUpdated { thread, .. } = push { Some(thread.map(|thread| thread.comments.len())) } else { None }).collect();
            assert_eq!(told, all, "{what}");
        }
    }

    /// Where a comment went is said as it is, once that can be read. (Faults: an agent that
    /// couldn't be read was said to have left the project, in every app and for good; one given
    /// its comment was waiting for it in every app, for good, where which pin's that is couldn't
    /// be read; an agent of the thread wasn't given a comment that couldn't be read back, nor the
    /// project's lead one kept while the agents couldn't be read, and nothing said so.)
    #[test]
    fn where_a_comment_went_is_said_once_it_can_be_read() {
        use ReceiptState::{Delivered, Kept};
        let at = Late::new();
        at.agent("scout");
        let on_it = Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: PinCommentAsk::Add { text: "On it.".into() } };
        ask(&at.eng, &agent_caller(&at.eng, "site", "scout"), on_it).unwrap();
        at.settled();
        let pushes = at.eng.subscribe_push();
        // (The pin's owner is a terminal, which takes no words.)
        let went = |thread: &PinThreadFull, nth: usize| {
            let to = |handle: &str| thread.comments[nth].receipts.iter().find(|r| r.to == handle).map(|r| (r.state, r.why.as_deref() == Some(LEFT)));
            [to("lead"), to("scout")]
        };
        let told = || pushes.try_iter().filter_map(|push| if let ServerPush::PinCommentsUpdated { thread, .. } = push { thread } else { None }).collect::<Vec<_>>();

        at.garbled("INSERT", "pin_comments", "body", || at.comment_refused("build"));
        at.settled();
        assert_eq!(told().iter().map(|thread| went(thread, 1)).collect::<Vec<_>>(), [[Some((Kept, false)); 2]]);

        // (One isn't kept while whom it goes to can't be read: the pin's owner, or who leads.)
        for table in ["agents", "trees"] {
            at.table(table, "away");
            at.comment_refused("build");
            at.table("away", table);
        }
        let read = Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: PinCommentAsk::Read { to: None } };
        at.table("agents", "away");
        assert!(ask(&at.eng, &person("kim"), read).unwrap_err().contains("The change was made"));
        at.table("away", "agents");
        at.settled();
        assert_eq!(told().iter().map(|thread| (thread.comments.len(), went(thread, 1))).collect::<Vec<_>>(), [(2, [Some((Kept, false)); 2])]);

        at.table("pin_comments", "away");
        at.given("scout", 2);
        at.table("away", "pin_comments");
        at.settled();
        assert_eq!(told().iter().map(|thread| went(thread, 1)).collect::<Vec<_>>(), [[Some((Kept, false)), Some((Delivered, false))]]);
    }

    #[test]
    fn pin_history_retries_a_failed_writer_without_waiting_for_another_change() {
        let at = Late::new();
        at.kept_for(&["lead"], "build", 1);
        at.settled();
        let pushes = at.eng.subscribe_push();
        at.eng.pin_changes.fail_writer.store(true, std::sync::atomic::Ordering::SeqCst);
        at.outage(|| assert!(at.eng.thread_told("site", "build").is_err()));
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let push = pushes.recv_timeout(end.saturating_duration_since(Instant::now())).expect("the recovered writer never sent the thread");
            if let ServerPush::PinCommentsUpdated { thread: Some(thread), .. } = push {
                assert_eq!(thread.comments.len(), 1);
                break;
            }
        }
    }

    #[test]
    fn pin_history_orders_attention_before_removing_the_pin() {
        let at = Late::new();
        let owner = agent_caller(&at.eng, "site", "b-1");
        let hold = &at.eng.pin_changes.record_hold;
        hold.hold(("site".into(), "pin attention".into()));
        std::thread::scope(|s| {
            let _release = LetGo(hold);
            let attention = Request::PinAttention { expected_created_at: None, expected_ask_id: None, tree_id: "site".into(), name: "build".into(), why: Some("Ready to ship?".into()) };
            let asks = s.spawn(|| ask(&at.eng, &owner, attention).unwrap());
            assert!(hold.reached(5));
            let remove = || ask(&at.eng, &owner, Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
            let free = at.eng.pin_writes.try_lock().is_ok();
            if free {
                remove();
            }
            hold.let_go();
            asks.join().unwrap();
            if !free {
                remove();
            }
        });
        let kinds = [EventKind::PinAsked, EventKind::PinRemoved];
        let recorded = at.eng.db.list_events_since("site", 0, &kinds, 10).unwrap();
        assert_eq!(recorded.iter().map(|e| e.kind).collect::<Vec<_>>(), kinds);
    }

    #[test]
    fn pin_history_does_not_give_the_next_agent_the_previous_agents_thread() {
        let at = Late::new();
        at.agent("scout");
        let scout = || agent_caller(&at.eng, "site", "scout");
        let comment = |who: &CallerContext, what| ask(&at.eng, who, Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: what });
        let add = |who: &CallerContext| comment(who, PinCommentAsk::Add { text: "Any news?".into() }).unwrap();
        add(&person("kim"));
        let ResponseData::PinComments(own) = add(&scout()) else { panic!() };
        let id = own.threads[0].comments.last().unwrap().id;
        comment(&scout(), PinCommentAsk::Read { to: None }).unwrap();
        ask(&at.eng, &CallerContext::operator(), Request::AgentPrune { tree_id: "site".into(), handle: "scout".into(), agent_id: None }).unwrap();
        at.agent("scout");
        let ResponseData::PinComments(now) = add(&person("kim")) else { panic!() };
        let thread = &now.threads[0];
        let me = olo_armada_proto::pin_board::Reader::Agent("scout".into());
        let new = thread.summary().new_for(&me);
        let waiting = at.eng.db.list_undelivered_inbox("site", "scout").unwrap();
        let edit = comment(&scout(), PinCommentAsk::Edit { id, text: "Mine now".into(), rev: None });
        let remove = comment(&scout(), PinCommentAsk::Remove { id });
        assert_eq!((new, waiting.len(), edit.is_ok(), remove.is_ok()), (3, 0, false, false));
    }

    #[test]
    fn pin_history_retries_receipts_after_a_database_write_failure() {
        let at = Late::new();
        at.settled();
        at.writer_asleep(|| {
            refused(&at.eng, "INSERT ON pin_comment_receipts WHEN NEW.recipient = 'b-1'", || {
                let add = PinCommentAsk::Add { text: "Which build?".into() };
                ask(&at.eng, &person("kim"), Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: add }).unwrap();
            });
            let taken = Late::taken(&at.eng, "lead", 1);
            assert_eq!(taken.len(), 1);
            refused(&at.eng, "UPDATE OF handing ON inbox WHEN NEW.handing = 0", || Late::gave(&at.eng, "lead", &taken));
        });
        at.settled();
        let read = Request::PinComments { tree_id: "site".into(), name: Some("build".into()), which: Default::default() };
        let ResponseData::PinComments(now) = ask(&at.eng, &person("kim"), read).unwrap() else { panic!() };
        let receipts = &now.threads[0].comments[0].receipts;
        let received = |who: &str| receipts.iter().find(|r| r.to == who).map(|r| r.state);
        assert_eq!((received("b-1"), received("lead")), (Some(ReceiptState::NotDelivered), Some(ReceiptState::Delivered)));
        assert!(at.eng.db.put_back_unconfirmed().unwrap().is_empty(), "a restart would deliver the same comment again");
    }

    #[test]
    fn pin_history_keeps_an_owner_with_a_source_that_cannot_be_detached() {
        let at = Late::new();
        let owner = agent_caller(&at.eng, "site", "b-1");
        at.source(&owner);
        let prune = || ask(&at.eng, &CallerContext::operator(), Request::AgentPrune { tree_id: "site".into(), handle: "b-1".into(), agent_id: None });
        at.table("pins", "missing");
        let read = prune();
        at.table("missing", "pins");
        assert!(read.unwrap_err().contains("db_error"));
        let write = refused(&at.eng, "UPDATE ON pins", prune);
        assert!(write.unwrap_err().contains("db_error"));
        assert!(at.eng.db.get_agent("site", "b-1").is_ok());
        assert!(at.pin().source.is_some());
        prune().unwrap();
        assert!(at.pin().source.is_none());
    }

    #[test]
    fn pin_history_distinguishes_an_unreadable_press_owner_from_a_missing_one() {
        let at = Late::new();
        at.eng.db.with_conn(|c| c.execute_batch("UPDATE agents SET status_note = X'00' WHERE handle = 'b-1'").unwrap());
        let cause = at.eng.db.get_agent("site", "b-1").unwrap_err().to_string();
        let press = Request::PinAction {
            owner_id: None,
            expected_created_at: None,
            tree_id: "site".into(),
            name: "build".into(),
            action: "go".into(),
            values: serde_json::json!({}),
            attached: None,
            grid: None,
            ticked: None,
        };
        assert!(ask(&at.eng, &person("kim"), press).is_err());
        let pin = at.eng.db.get_pin("site", "build").unwrap().unwrap();
        assert_eq!(pin.presses.last().unwrap().failed.as_deref(), Some(cause.as_str()));
    }

    /// A comment is for the agents that are there as it is written: one that has left before it
    /// is given it isn't, nor is another of its name, made then or later. (Faults: it was kept by
    /// the name for whoever had it next, and said to be waiting for that one; or, where that is a
    /// person's terminal, said to be for one that takes no words, still so where that one's own
    /// row couldn't be read.)
    #[test]
    fn a_comment_for_an_agent_that_left_reaches_no_other_of_its_name() {
        for next in ["an agent", "a person's terminal", "an agent, later", "an agent, none of them read since", "a person's terminal, its note not read since"] {
            let at = Late::new();
            at.agent("scout");
            let ask_of = |text: &str| Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: PinCommentAsk::Add { text: text.into() } };
            ask(&at.eng, &agent_caller(&at.eng, "site", "scout"), ask_of("On it.")).unwrap();
            // (The lead is given it before the scout is.)
            let (hold, refused) = (&at.eng.pin_changes.numbers_hold, &at.eng.pin_changes.record_hold);
            hold.hold(("scout".into(), "a comment".into()));
            let commented = std::thread::spawn({
                let (eng, which) = (at.eng.clone(), ask_of("Which build?"));
                move || ask(&eng, &person("kim"), which)
            });
            assert!(hold.reached(75), "never on its way to the scout");
            ask(&at.eng, &CallerContext::operator(), Request::AgentPrune { tree_id: "site".into(), handle: "scout".into(), agent_id: None }).unwrap();
            match next {
                "an agent" => at.agent("scout"),
                "a person's terminal" | "a person's terminal, its note not read since" => {
                    let shell = AgentManifest { role: Some(olo_armada_proto::TERMINAL_ROLE.into()), ..AgentManifest::minimal("site", "scout", CliKind::Command, "/srv/site") };
                    ask(&at.eng, &person("kim"), Request::AgentUpsert { manifest: shell, start_now: false }).unwrap();
                    assert!(at.eng.is_persons_terminal("site", "scout"));
                }
                "an agent, none of them read since" => at.agent("scout"),
                _ => {}
            }
            // (Refused, and then what is asked of the agents again can't be read.)
            let since = match next {
                "an agent, none of them read since" => Some(("ALTER TABLE agents RENAME TO away", "ALTER TABLE away RENAME TO agents")),
                "a person's terminal, its note not read since" => Some(("UPDATE agents SET status_note = X'00' WHERE handle = 'scout' AND pruned = 0", "UPDATE agents SET status_note = NULL")),
                _ => None,
            };
            if let Some((unread, read)) = since {
                let set = |to: &str| at.eng.db.with_conn(|c| c.execute_batch(to).unwrap());
                refused.hold(("scout".into(), "refused".into()));
                hold.let_go();
                assert!(refused.reached(75), "never refused");
                set(unread);
                refused.let_go();
                // (The thread is read to answer with, and who of it runs.)
                assert_eq!(commented.join().unwrap().is_ok(), next != "an agent, none of them read since");
                set(read);
            } else {
                hold.let_go();
                commented.join().unwrap().unwrap();
            }
            if next == "an agent, later" {
                at.agent("scout");
            }
            assert!(at.eng.db.list_undelivered_inbox("site", "scout").unwrap().is_empty(), "kept for {next}");
            let read = Request::PinComments { tree_id: "site".into(), name: Some("build".into()), which: Default::default() };
            let Ok(ResponseData::PinComments(kept)) = ask(&at.eng, &person("kim"), read) else { panic!("no thread") };
            let went: Vec<_> = kept.threads[0].comments[1].receipts.iter().filter(|r| r.to != "b-1").map(|r| (r.to.as_str(), r.state, r.why.as_deref())).collect();
            assert_eq!(went, [("lead", ReceiptState::Kept, None), ("scout", ReceiptState::NotDelivered, Some(LEFT))], "its name now: {next}");
        }
    }

    /// A thread is told again when an agent was given a comment of it, once, whoever else tells it
    /// meanwhile: it is owed from the moment its receipt says so till it is told as it was read
    /// after that. (Faults: every app was told the same thread twice, or never that the comment
    /// was given.)
    #[test]
    fn what_agents_were_given_is_told_once_with_its_thread() {
        /// What happened, what is told then, and how it came to be.
        type Case = (&'static str, &'static [(&'static str, usize)], fn(&Late));
        let cases: [Case; 14] = [
            ("told since it couldn't be read", &[("build", 1)], |at| {
                at.outage(|| at.given("lead", 1));
                at.seen("build");
                assert_eq!(at.remembered(), (vec![], 0), "the writer wakes for nothing");
            }),
            ("given to two while it couldn't be read", &[("build", 2)], |at| {
                at.outage(|| ["lead", "scout"].iter().for_each(|to| at.given(to, 1)));
            }),
            ("read before it was given", &[("build", 0), ("build", 1)], |at| {
                at.as_held("thread", |eng| Late::tell(eng, "build"), || at.outage(|| at.given("lead", 1)));
            }),
            ("read as it is about to be confirmed", &[("build", 0), ("build", 1)], |at| {
                at.as_held("giving", |eng| Late::give(eng, "lead", 1), || Late::tell(&at.eng, "build"));
            }),
            ("left to one that read before it was given", &[("build", 0), ("build", 1)], |at| {
                at.writer_free();
                at.as_held("thread", |eng| Late::tell(eng, "build"), || at.given("lead", 1));
                super::super::tests::until("the writer has told it", 75, &|| at.remembered().0.is_empty());
            }),
            ("read after it was given to one and before the other", &[("build", 1), ("build", 2)], |at| {
                at.outage(|| at.given("lead", 1));
                at.as_held("thread", |eng| Late::tell(eng, "build"), || at.outage(|| at.given("scout", 1)));
            }),
            ("told as it is confirmed", &[("build", 1)], |at| {
                let before = at.eng.db.pin_threads_said();
                at.as_held(
                    "given",
                    |eng| Late::give(eng, "lead", 1),
                    || {
                        at.seen("build");
                        // (And one that read before that ends after it.)
                        at.eng.read_and_told(&Untold::Thread("site".into(), "build".into()), PINS_PUSHED_EVERY, || Ok((before, ()))).unwrap();
                    },
                );
            }),
            ("given as a pin is being written", &[("build", 1)], |at| {
                at.as_written(1, |eng| Late::give(eng, "lead", 1), || super::super::tests::until("it is told", 75, &|| at.remembered() == (vec![], 0)));
            }),
            ("left to the writer, a pin being written", &[("build", 1)], |at| {
                at.outage(|| at.given("lead", 1));
                at.eng.pin_changes.pending.lock().unwrap().pushed.insert("site".into(), Pushed { at: Instant::now() - PINS_PUSHED_EVERY, held: true, unread: false });
                at.minute_past();
                let _writing = at.eng.pin_writes.lock().unwrap();
                at.writer_woken();
                super::super::tests::until("the writer has told it", 75, &|| at.remembered() == (vec![], 0));
            }),
            ("left to one that read before it was given, the writer's next minute far off", &[("build", 1), ("build", 2)], |at| {
                let build = Untold::Thread("site".into(), "build".into());
                at.outage(|| at.given("lead", 1));
                at.due(&build, Some(Instant::now() + PIN_CHANGES_EVERY)).expect("owed no more");
                at.writer_free();
                at.as_held(
                    "thread",
                    |eng| Late::tell(eng, "build"),
                    || {
                        at.given("scout", 1);
                        assert!(at.due(&build, None).unwrap() <= Instant::now() + PINS_PUSHED_EVERY, "it waits out the minute");
                    },
                );
                super::super::tests::until("the writer has told it", 75, &|| at.remembered().0.is_empty());
            }),
            ("given while the writer couldn't read it, and left to one that read before", &[("build", 1), ("build", 2)], |at| {
                let build = Untold::Thread("site".into(), "build".into());
                at.outage(|| at.given("lead", 1));
                at.due(&build, Some(Instant::now())).expect("owed no more");
                at.writer_free();
                let began = at.eng.pin_changes.pending.lock().unwrap().begun(&at.eng.db, Some(&build));
                at.as_held(
                    "thread",
                    |eng| Late::tell(eng, "build"),
                    || {
                        let ids: Vec<String> = Late::taken(&at.eng, "scout", 1).into_iter().map(|item| item.id).collect();
                        let given = at.eng.confirmed_given("site", &ids);
                        // (As the writer reads it.)
                        at.eng.read_and_told_as(began, &build, PIN_CHANGES_EVERY, || Err::<(u64, ()), _>(crate::db::DbError::Busy)).unwrap_err();
                        at.eng.threads_owed_told(&given);
                        assert!(at.due(&build, None).unwrap() <= Instant::now() + PINS_PUSHED_EVERY, "it waits out a minute that began without it");
                    },
                );
                super::super::tests::until("the writer has told it", 75, &|| at.remembered().0.is_empty());
            }),
            ("its receipt not saying which pin it is on", &[("build", 1)], |at| {
                assert_eq!(at.eng.db.with_conn(|c| c.execute("UPDATE pin_comment_receipts SET pin = X'00' WHERE pin = 'build' AND recipient = 'lead'", []).unwrap()), 1);
                at.given("lead", 1);
            }),
            ("told as the thread before it is", &[("notes", 1), ("build", 1)], |at| {
                at.as_held("thread", |eng| Late::give(eng, "lead", 2), || at.seen("notes"));
            }),
            ("being told as the writer comes to it", &[("build", 1)], |at| {
                let build = Untold::Thread("site".into(), "build".into());
                at.outage(|| at.given("lead", 1));
                at.as_held(
                    "thread",
                    |eng| Late::tell(eng, "build"),
                    || {
                        let from = Instant::now();
                        at.due(&build, Some(from)).expect("owed no more");
                        at.writer_woken();
                        super::super::tests::until("the writer has come to it", 75, &|| at.due(&build, None).is_none_or(|due| due > from));
                        assert!(at.due(&build, None).is_none_or(|due| due >= from + PINS_PUSHED_EVERY), "come to again at once, over and over");
                    },
                );
            }),
        ];
        for (what, all, happens) in cases {
            let at = Late::new();
            at.agent("scout");
            pin(&at.eng, "notes");
            at.kept_for(&["lead", "scout"], "build", 1);
            at.kept_for(&["lead"], "notes", 1);
            at.settled();
            let pushes = at.eng.subscribe_push();
            at.writer_asleep(|| happens(&at));
            at.settled();
            assert_eq!(Late::threads(&pushes), all.iter().map(|&(name, given)| (name.to_owned(), given)).collect::<Vec<_>>(), "{what}");
            assert_eq!(at.remembered(), (vec![], 0), "{what}");
        }
    }

    /// Whatever agents are given while no comment can be read, the threads that is of are each told
    /// once after, where nothing has told them since, and no other is. (Faults: one thread was
    /// told once for each delivery, or again though it had been told since, or never; or every
    /// thread an agent had been given anything of since then was.)
    #[test]
    fn what_agents_were_given_while_no_comment_could_be_read_is_told_once() {
        /// Enough of them that each can't be remembered by itself.
        const MANY: usize = 201;
        type Case = (&'static str, &'static [(&'static str, usize)], fn(&Late));
        let cases: [Case; 5] = [
            ("three pins", &[("p-0", MANY), ("p-1", MANY), ("p-2", MANY)], |at| {
                at.eng.db.add_inbox_entry("site", "scout", "Hello.", &crate::db::unknown_sender(), false, olo_armada_proto::InboxKind::Message, None).unwrap();
                at.outage(|| at.given("scout", 1));
                assert_eq!(at.remembered(), (vec![], 0), "a message is no comment");
                ["p-0", "p-1", "p-2"].iter().for_each(|name| at.kept_for(&["scout"], name, MANY));
                at.outage(|| (0..3).for_each(|_| at.given("scout", MANY)));
            }),
            ("one told before the others were given", &[("p-0", MANY), ("p-1", MANY)], |at| {
                ["p-0", "p-1"].iter().for_each(|name| at.kept_for(&["scout"], name, MANY));
                at.outage(|| at.given("scout", MANY));
                at.seen("p-0");
                at.outage(|| at.given("scout", MANY));
            }),
            ("one told since the others were taken", &[("p-0", 1), ("p-1", MANY)], |at| {
                at.kept_for(&["scout"], "p-1", MANY);
                at.kept_for(&["lead"], "p-0", 1);
                let taken = Late::taken(&at.eng, "scout", MANY);
                at.given("lead", 1);
                at.outage(|| Late::gave(&at.eng, "scout", &taken));
            }),
            ("those confirmed first known last", &[("p-0", MANY), ("p-1", MANY)], |at| {
                let relayed = MessageEnvelope::Relayed { original_person: "kim".into(), via_agent: "b-1".into(), via_session_id: "s".into() };
                at.kept_for(&["lead"], "p-0", MANY);
                at.kept_from(&relayed, &["scout"], "p-1", MANY);
                at.table("pin_comments", "away");
                at.as_written(
                    MANY,
                    |eng| Late::give(eng, "lead", MANY),
                    || {
                        at.given("scout", MANY);
                        at.table("away", "pin_comments");
                        let hold = &at.eng.pin_changes.numbers_hold;
                        hold.hold(("site".into(), "thread".into()));
                        at.writer_woken();
                        at.minute_past();
                        assert!(hold.reached(75), "the writer never woke");
                        at.table("pin_comments", "away");
                    },
                );
                at.table("away", "pin_comments");
                at.eng.pin_changes.numbers_hold.let_go();
            }),
            ("one read before told last", &[("p-0", MANY), ("p-0", 0)], |at| {
                at.kept_for(&["scout"], "p-0", MANY);
                at.as_held(
                    "thread",
                    |eng| Late::tell(eng, "p-0"),
                    || {
                        at.outage(|| at.given("scout", MANY));
                        at.seen("p-0");
                    },
                );
            }),
        ];
        for (what, all, happens) in cases {
            let at = Late::new();
            at.agent("scout");
            ["p-0", "p-1", "p-2"].iter().for_each(|name| pin(&at.eng, name));
            at.settled();
            let pushes = at.eng.subscribe_push();
            at.writer_asleep(|| happens(&at));
            at.settled();
            let mut told = Late::threads(&pushes);
            if what != "one read before told last" {
                told.sort();
            }
            assert_eq!(told, all.iter().map(|&(name, given)| (name.to_owned(), given)).collect::<Vec<_>>(), "{what}");
            assert_eq!(at.remembered(), (vec![], 0), "{what}");
        }
    }

    /// A comment that can't be read keeps no other's receipt from the apps, given with it or while
    /// none could be read, however many such there are; its own thread is never given without it,
    /// and is told once it can be read. Meanwhile the threads owed are all that is remembered,
    /// whatever pins come and go. (Faults: neither was told, for as long as the one couldn't be
    /// read; and the comments of every thread told were remembered as long, those of pins removed
    /// too.)
    #[test]
    fn a_comment_that_cannot_be_read_keeps_no_other_waiting() {
        for (unread, none_read, garbled) in [(1, false, "CAST(pin AS BLOB)"), (201, true, "X'00'")] {
            let at = Late::new();
            at.agent("scout");
            let passing = ["p-0", "p-1", "p-2"];
            passing.iter().chain(&["notes"]).for_each(|name| pin(&at.eng, name));
            at.kept_for(&["scout"], "notes", unread);
            at.kept_for(&["scout"], "build", 1);
            at.settled();
            let pushes = at.eng.subscribe_push();
            let told = |name: &str| Late::threads(&pushes).into_iter().filter(|(pin, _)| pin == name).map(|(_, given)| given).collect::<Vec<_>>();
            let set = |to: &str, which: &str| at.eng.db.with_conn(|c| c.execute(&format!("UPDATE pin_comments SET pin = {to} WHERE {which}"), []).unwrap());
            let [build, notes] = ["build", "notes"].map(|name| Untold::Thread("site".into(), name.into()));
            assert_eq!(set(garbled, "pin = 'notes'"), unread);
            at.writer_asleep(|| {
                if none_read {
                    at.outage(|| at.given("scout", unread + 1));
                    at.due(&build, Some(Instant::now()));
                } else {
                    at.given("scout", 2);
                    assert_eq!(told("build"), [1], "at once");
                }
                let owed = at.remembered();
                for name in passing {
                    at.kept_for(&["scout"], name, 3);
                    at.given("scout", 3);
                    // (Refused, though it was made: the project's pins can't all be read.)
                    assert!(ask(&at.eng, &person("kim"), Request::PinRemove { tree_id: "site".into(), name: name.into() }).is_err());
                }
                assert_eq!(at.remembered(), owed, "more is kept with every pin that goes");
            });
            super::super::tests::until("the other is told", 75, &|| at.due(&build, None).is_none());
            // The writer reads it again, its time come.
            for _ in 0..3 {
                let from = Instant::now();
                at.due(&notes, Some(from)).expect("owed no more");
                at.eng.ensure_pin_writer();
                super::super::tests::until("the writer has read it", 75, &|| at.due(&notes, None).is_some_and(|due| due > from));
            }
            assert_eq!(told("build"), if none_read { vec![1] } else { vec![] }, "{unread} that can't be read");
            assert_eq!(at.remembered(), (vec!["notes".to_owned()], 0));
            let read = || ask(&at.eng, &person("kim"), Request::PinComments { tree_id: "site".into(), name: Some("notes".into()), which: Default::default() });
            assert!(read().is_err(), "a thread given as whole without its comment");
            if none_read {
                // (Its pin removed, and another made of its name.)
                ask(&at.eng, &person("kim"), Request::PinRemove { tree_id: "site".into(), name: "notes".into() }).unwrap();
                assert_eq!(at.remembered(), (vec![], 0), "the thread of a pin that is gone is owed");
                pin(&at.eng, "notes");
                at.kept_for(&["scout"], "notes", 1);
                assert!(read().is_ok(), "the damaged comments were the pin's before it");
            } else {
                set("'notes'", "typeof(pin) = 'blob'");
                at.settled();
                assert_eq!(told("notes"), [1]);
            }
        }
    }

    /// A pin removed takes its whole thread with it, what of it can't be read too, and every app
    /// is told. (Faults: a comment that couldn't say which pin it was on was left behind, or a
    /// receipt that couldn't: no thread of the project was read again, nor its board, and, put
    /// right, the comment was on the next pin of that name; the apps went on showing the thread.)
    #[test]
    fn a_pin_removed_takes_what_cannot_be_read_of_its_thread() {
        const BYTES: &str = "pin = CAST(pin AS BLOB)";
        let cases: [(&str, &str, &[&str]); 11] = [
            ("pin_comments", BYTES, &["lead"]),
            ("pin_comments", "pin = X'00'", &["lead"]),
            // (For nobody: no receipt says which pin it is on.)
            ("pin_comments", BYTES, &[]),
            ("pin_comment_receipts", BYTES, &["lead"]),
            ("pin_comment_receipts", "pin = X'00'", &["lead"]),
            ("pin_comment_receipts", "comment = X'00'", &["lead"]),
            // A damaged receipt must never claim another pin's comment.
            ("pin_comment_receipts", "comment = CAST((SELECT id FROM pin_comments WHERE pin = 'build') AS BLOB)", &["lead"]),
            ("pin_comment_receipts", "comment = (SELECT id FROM pin_comments WHERE pin = 'build'), recipient = 'other'", &["lead"]),
            ("pin_threads", BYTES, &["lead"]),
            ("pin_comment_seen", BYTES, &["lead"]),
            ("pin_person_folds", BYTES, &["lead"]),
        ];
        for (table, garbled, to) in cases {
            let what = format!("{table}: {garbled}, kept for {to:?}");
            let at = Late::new();
            pin(&at.eng, "notes");
            at.kept_for(&["lead"], "build", 1);
            let rows = || at.eng.db.with_conn(|c| c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get::<_, i64>(0)).unwrap());
            let without = rows();
            at.kept_for(to, "notes", 1);
            at.seen("notes");
            ask(&at.eng, &person("kim"), Request::PinComment { tree_id: "site".into(), name: "notes".into(), ask: PinCommentAsk::Resolve }).unwrap();
            at.eng.db.set_person_folds("site", Some(&["notes"]), "kim", &[String::new()], Some(true)).unwrap();
            at.settled();
            let read = |name: Option<&str>| match ask(&at.eng, &person("kim"), Request::PinComments { tree_id: "site".into(), name: name.map(str::to_owned), which: Default::default() }) {
                Ok(ResponseData::PinComments(kept)) => Some(kept.threads.iter().map(|thread| (thread.pin.clone(), thread.comments[0].receipts.len())).collect::<Vec<_>>()),
                _ => None,
            };
            let pushes = at.eng.subscribe_push();
            assert_eq!(at.eng.db.with_conn(|c| c.execute(&format!("UPDATE {table} SET {garbled} WHERE pin = 'notes'"), []).unwrap()), 1, "{what}");
            let was = read(Some("notes"));

            let removed = ask(&at.eng, &person("kim"), Request::PinRemove { tree_id: "site".into(), name: "notes".into() });
            let gone: Vec<_> = pushes.try_iter().filter_map(|push| if let ServerPush::PinCommentsUpdated { name, thread, .. } = push { Some((name, thread.is_none())) } else { None }).collect();
            assert_eq!(gone, [("notes".to_owned(), true)], "{what}");
            assert!(removed.is_ok(), "{what}: {}", removed.unwrap_err());
            assert_eq!(rows(), without, "{what}: left behind");
            assert_eq!(read(None), Some(vec![("build".to_owned(), 1)]), "{what}");
            // (It was given whole, or not at all.)
            let whole = table != "pin_comments" && !garbled.starts_with("comment");
            assert_eq!(was, whole.then(|| vec![("notes".to_owned(), 1)]), "{what}");
        }
    }

    /// What is written of a comment is kept only where it can still say which pin it is on.
    /// (Fault: its author was answered with the thread as if it had never been there, and the
    /// agents were given it all the same.)
    #[test]
    fn a_comment_that_cannot_say_its_pin_is_not_kept() {
        let cases = [("INSERT", "added"), ("UPDATE", "edited"), ("UPDATE", "removed")];
        for (put, what) in cases {
            let at = Late::new();
            let comment = |asked: PinCommentAsk| ask(&at.eng, &person("kim"), Request::PinComment { tree_id: "site".into(), name: "build".into(), ask: asked });
            let Ok(ResponseData::PinComments(first)) = comment(PinCommentAsk::Add { text: "On it?".into() }) else { panic!("no thread") };
            at.settled();
            let is = || (serde_json::to_value(at.eng.db.pin_threads("site", Some("build")).unwrap().1).unwrap(), at.eng.db.list_undelivered_inbox("site", "lead").unwrap().len());
            let was = is();
            let pushes = at.eng.subscribe_push();
            let (id, text) = (first.threads[0].comments[0].id, "Which build?".to_owned());
            let asked = match what {
                "added" => PinCommentAsk::Add { text },
                "edited" => PinCommentAsk::Edit { id, text, rev: None },
                _ => PinCommentAsk::Remove { id },
            };
            at.garbled(put, "pin_comments", "pin", || {
                let why = comment(asked).unwrap_err();
                assert!(!why.contains("The change was made"), "{what}: {why}");
            });
            assert_eq!(is(), was, "{what}");
            assert_eq!(Late::threads(&pushes), [], "{what}");
        }
    }

    /// What was told is remembered no longer than something that began before it goes on, whatever
    /// has begun since. (Fault: where there is always something going on, as many would be
    /// remembered as there ever were pins.)
    #[test]
    fn what_was_told_is_forgotten_once_nothing_older_goes_on() {
        let at = Late::new();
        pin(&at.eng, "notes");
        at.settled();
        std::thread::scope(|scope| {
            let telling = at.eng.pin_changes.telling_projects.lock().unwrap();
            at.as_held(
                "thread",
                |eng| Late::tell(eng, "build"),
                || {
                    Late::tell(&at.eng, "notes");
                    let eng = &*at.eng;
                    scope.spawn(move || eng.projects_changed().unwrap());
                    super::super::tests::until("the projects are about to be told", 75, &|| at.remembered().1 == 3);
                },
            );
            assert_eq!(at.remembered(), (vec![], 1), "the projects are all that goes on");
            drop(telling);
        });
    }

    /// One pin's comments are read and written, whatever is kept of another's that can't be
    /// read. (Fault: one row of one thread's refused every comment on every pin of the project.)
    #[test]
    fn a_pins_comments_need_no_other_pins_to_be_read() {
        let at = Late::new();
        let kim = person("kim");
        pin(&at.eng, "notes");
        let comment = |name: &str, what: PinCommentAsk| ask(&at.eng, &kim, Request::PinComment { tree_id: "site".into(), name: name.into(), ask: what });
        for what in [PinCommentAsk::Add { text: "Which build?".into() }, PinCommentAsk::Read { to: None }, PinCommentAsk::Resolve] {
            comment("notes", what).unwrap();
        }
        at.eng.db.set_person_folds("site", Some(&["notes"]), "kim", &[String::new()], Some(true)).unwrap();
        for (table, column) in [("pin_comments", "author"), ("pin_comment_seen", "reader"), ("pin_threads", "resolved_by"), ("pin_person_folds", "person")] {
            let cast = |to: &str| at.eng.db.with_conn(|c| c.execute(&format!("UPDATE {table} SET {column} = CAST({column} AS {to}) WHERE pin = 'notes'"), []).unwrap());
            assert_eq!(cast("BLOB"), 1, "{table}");
            assert!(at.eng.db.list_pins("site").is_err(), "{table} is read");
            comment("build", PinCommentAsk::Add { text: table.into() }).unwrap();
            let read = |name: &str| ask(&at.eng, &kim, Request::PinComments { tree_id: "site".into(), name: Some(name.into()), which: Default::default() });
            let Ok(ResponseData::PinComments(kept)) = read("build") else { panic!("{table}: {:?}", read("build")) };
            assert_eq!(kept.threads[0].comments.last().unwrap().text, table);
            assert!(read("gone").unwrap_err().contains("no_such_pin"), "{table}");
            cast("TEXT");
        }
    }

    /// What couldn't be read to tell the apps of it is read again a second after, then each
    /// minute for as long as it can't be, and not as the writer wakes for something else.
    /// (Faults: a comment that could be read a moment after was told a minute after, the first or
    /// one written since; the host's database was read each second for as long as one row of it
    /// couldn't be.)
    #[test]
    fn what_cannot_be_read_is_read_again_in_a_second_then_each_minute() {
        let at = Late::new();
        ["notes", "later", "other"].iter().for_each(|name| pin(&at.eng, name));
        at.settled();
        let thread = |name: &str| Untold::Thread("site".into(), name.into());
        let due = |what: &Untold| at.due(what, None);
        let read_again_after = |wait: Duration, what: &Untold, read: &dyn Fn(Instant)| {
            let from = Instant::now();
            read(from);
            let again = due(what).expect("still owed");
            assert!((from + wait..=Instant::now() + wait).contains(&again), "read again in {:?}, not {wait:?}", again - from);
        };
        // The writer reading it, its time come.
        let by_the_writer = |what: &Untold| {
            read_again_after(PIN_CHANGES_EVERY, what, &|from| {
                at.due(what, Some(from)).unwrap();
                at.eng.ensure_pin_writer();
                super::super::tests::until("the writer has read it", 75, &|| due(what).is_some_and(|due| due > from));
            });
        };
        [("notes", 3), ("later", 1)].iter().for_each(|&(name, most)| at.kept_for(&["lead"], name, most));
        at.eng.db.with_conn(|c| c.execute("UPDATE pin_comments SET pin = CAST(pin AS BLOB)", []).unwrap());
        at.garbled("INSERT", "pin_comments", "body", || {
            at.unlisted(|| {
                let all = [thread("build"), Untold::Projects, thread("notes")];
                at.writer_asleep(|| {
                    read_again_after(PINS_PUSHED_EVERY, &all[0], &|_| at.comment_refused("build"));
                    read_again_after(PINS_PUSHED_EVERY, &all[1], &|_| assert!(at.eng.projects_changed().is_err()));
                    read_again_after(PINS_PUSHED_EVERY, &all[2], &|_| at.given("lead", 1));
                    let then = due(&all[2]);
                    at.given("lead", 1);
                    assert_eq!(due(&all[2]), then, "put off by the next");
                    // (What is new of it is read in a second all the same, its minute begun.)
                    let changed: [&dyn Fn(); 2] = [&|| at.comment_refused("build"), &|| at.given("lead", 1)];
                    for (what, changed) in [&all[0], &all[2]].into_iter().zip(changed) {
                        at.due(what, Some(Instant::now() + PIN_CHANGES_EVERY)).unwrap();
                        read_again_after(PINS_PUSHED_EVERY, what, &|_| changed());
                    }
                });
                for _ in 0..2 {
                    all.iter().for_each(by_the_writer);
                }
                let then = all.each_ref().map(due);
                at.comment_refused("other");
                at.given("lead", 1);
                ["other", "later"].iter().for_each(|name| by_the_writer(&thread(name)));
                assert_eq!(all.each_ref().map(due), then, "another moved their minute");
            });
        });
        // All of it can be read now, and is told as its own time comes.
        at.eng.db.with_conn(|c| c.execute("UPDATE pin_comments SET pin = CAST(pin AS TEXT)", []).unwrap());
        for what in [thread("build"), thread("notes"), Untold::Projects] {
            at.due(&what, Some(Instant::now() + 10 * PIN_CHANGES_EVERY)).expect("still owed");
        }
        let pushes = at.eng.subscribe_push();
        for name in ["other", "later"] {
            at.due(&thread(name), Some(Instant::now())).expect("still owed");
            at.eng.ensure_pin_writer();
            super::super::tests::until("the writer has told it", 75, &|| due(&thread(name)).is_none());
        }
        assert_eq!(Late::threads(&pushes).into_iter().map(|(name, _)| name).collect::<Vec<_>>(), ["other", "later"], "told before its time");
    }

    /// The second in which a project's pins aren't told again is counted from when they were told,
    /// however long they took to read, and one told at once isn't told again by the writer that
    /// woke for the one held before it. (Fault: two pushes of every pin right after one another.)
    #[test]
    fn the_second_between_pushes_begins_as_the_pins_are_told() {
        let at = Late::new();
        at.settled();
        let changes = &at.eng.pin_changes;
        // They take long to read.
        changes.pending.lock().unwrap().pushed.clear();
        changes.numbers_hold.hold(("site".into(), "told".into()));
        let first = std::thread::spawn({
            let eng = at.eng.clone();
            move || _ = eng.pins_told("site").unwrap()
        });
        assert!(changes.numbers_hold.reached(75), "never read");
        let read = Instant::now();
        changes.numbers_hold.let_go();
        first.join().unwrap();
        assert!(changes.pending.lock().unwrap().pushed["site"].at >= read, "counted from before they were told");

        // One is held, and the writer awake for it, as they are told at once.
        at.settled();
        let pushes = at.eng.subscribe_push();
        changes.numbers_hold.hold(("site".into(), "held".into()));
        changes.pending.lock().unwrap().pushed.insert("site".into(), Pushed { at: Instant::now() - PINS_PUSHED_EVERY, held: true, unread: false });
        at.eng.ensure_pin_writer();
        assert!(changes.numbers_hold.reached(75), "the writer never woke");
        if let Some(p) = changes.pending.lock().unwrap().pushed.get_mut("site") {
            p.at -= PINS_PUSHED_EVERY;
        }
        at.eng.pins_told("site").unwrap();
        changes.numbers_hold.let_go();
        at.settled();
        assert_eq!(pushes.try_iter().filter(|push| matches!(push, ServerPush::PinsUpdated { .. })).count(), 1);
    }

    /// The pins that want a person are counted in every project's list once the pins can be told,
    /// though they couldn't be as that changed, twice. (Fault: the count was taken for told as the
    /// pins were read, the bands not: other projects' windows never had it.)
    #[test]
    fn a_pin_that_wants_someone_is_counted_once_the_pins_can_be_told() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.settled();
        let pushes = at.eng.subscribe_push();
        at.table("pin_bands", "away");
        let wants = Request::PinAttention { expected_created_at: None, expected_ask_id: None, tree_id: "site".into(), name: "build".into(), why: Some("Pick one".into()) };
        at.unreadable(|| assert!(ask(&at.eng, &b1, wants).is_err()));
        super::super::tests::until("the pins read again, their bands not", 75, &|| at.eng.pin_changes.pending.lock().unwrap().pushed.get("site").is_some_and(|p| p.unread));
        at.table("away", "pin_bands");
        at.settled();
        let told: Vec<Option<usize>> = pushes
            .try_iter()
            .filter_map(|push| match push {
                ServerPush::PinsUpdated { .. } => Some(None),
                ServerPush::TreesUpdated(trees) => Some(trees.iter().find(|t| t.tree_id == "site").map(|t| t.pins_wanting)),
                _ => None,
            })
            .collect();
        assert_eq!(told, [None, Some(1)]);
    }

    /// A pin that wanted a person as the daemon stopped, and is removed once it runs again, is
    /// counted no more in every project's list. (Fault: the first count this run made, 0, was
    /// taken for the one the apps had, and other projects' windows kept the mark of one.)
    #[test]
    fn a_pin_that_wanted_someone_before_a_restart_is_counted_out() {
        let at = Late::new();
        let wants = Request::PinAttention { expected_created_at: None, expected_ask_id: None, tree_id: "site".into(), name: "build".into(), why: Some("Pick one".into()) };
        ask(&at.eng, &agent_caller(&at.eng, "site", "b-1"), wants).unwrap();
        let at = at.restarted();
        let pushes = at.eng.subscribe_push();
        ask(&at.eng, &person("kim"), Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
        at.settled();
        let wanting: Vec<usize> =
            pushes.try_iter().filter_map(|push| if let ServerPush::TreesUpdated(trees) = push { trees.iter().find(|t| t.tree_id == "site").map(|t| t.pins_wanting) } else { None }).collect();
        assert_eq!(wanting, [0]);
    }

    /// The host's projects are told once they can be listed, each with how many of its pins want
    /// someone. Till then no app is told that there are none, nor is whoever changed one.
    /// (Faults: one row of another project's that couldn't be read took every window out of its
    /// project; a first count of 0 made then was taken for told, so that other projects' windows
    /// kept the mark of one; and whoever made a project was told that nothing was changed, and,
    /// asking again as they were told to, that its name was taken.)
    #[test]
    fn the_projects_are_told_once_they_can_be_listed() {
        let at = Late::new();
        let wants = Request::PinAttention { expected_created_at: None, expected_ask_id: None, tree_id: "site".into(), name: "build".into(), why: Some("Pick one".into()) };
        ask(&at.eng, &agent_caller(&at.eng, "site", "b-1"), wants).unwrap();
        let at = at.restarted();
        let pushes = at.eng.subscribe_push();
        at.unlisted(|| {
            ask(&at.eng, &person("kim"), Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
            let rename = |name: &str| Request::ProjectEdit { tree_id: "site".into(), name: Some(name.into()), root_cwd: None, make_folder: false, accent: None };
            let make = |name: &str| Request::ProjectCreate { name: name.into(), root_cwd: at._dir.to_string_lossy().into_owned(), make_folder: false, accent: None };
            let send = |change| super::super::tests::ask(&at.eng, &person("kim"), change);
            let kept = |change| {
                let reply = send(change);
                assert_eq!((reply.ok, reply.error_code.as_deref()), (false, Some("db_error")), "{:?}", reply.error);
                let why = reply.error.as_deref().unwrap();
                assert!(why.contains("The change was made") && !why.contains("nothing was changed"), "{why}");
            };
            kept(rename("Front"));
            kept(make("Cellar"));
            at.held(|| {
                // The edit needs an immediate transaction across all attached databases.
                // Creation writes to the main database before it reads the locked pin counts.
                let refused = send(rename("Shop Front"));
                assert_eq!((refused.ok, refused.error_code.as_deref()), (false, Some("busy")), "{:?}", refused.error);
                assert!(refused.error.as_deref().unwrap().contains("nothing was changed"), "{:?}", refused.error);
                assert_eq!(at.eng.db.get_tree("site").unwrap().name, "Front");
                kept(make("Stock Room"));
            });
            kept(rename("Shop Front"));
        });
        at.settled();
        let each = |trees: Vec<olo_armada_proto::TreeSummary>| trees.into_iter().filter(|t| t.tree_id != "t").map(|t| (t.name, t.pins_wanting)).collect::<Vec<_>>();
        let told: Vec<_> = pushes.try_iter().filter_map(|push| if let ServerPush::TreesUpdated(trees) = push { Some(each(trees)) } else { None }).collect();
        assert_eq!(told, [["Cellar", "Shop Front", "Stock Room"].map(|name| (name.to_owned(), 0))]);
    }

    /// Pins read before another change of them are never told after it, though that couldn't be
    /// read as it was made. (Faults: a source paused, or a press answered, as the pin was given a
    /// new title showed every app the old one, till something else changed; and took off the push
    /// owed them for it.)
    #[test]
    fn pins_read_before_a_change_are_not_told_after_it() {
        for (answered, unread) in [(false, false), (false, true), (true, true)] {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            at.source(&b1);
            let (tree_id, name) = ("site".to_owned(), "build".to_owned());
            // (Kept, though b-1 is a terminal, which takes none.)
            let _ = ask(
                &at.eng,
                &person("kim"),
                Request::PinAction { owner_id: None, expected_created_at: None, tree_id, name, action: "go".into(), values: serde_json::Value::Null, attached: None, grid: None, ticked: None },
            );
            let press = at.pin().presses.last().map(|press| press.id.clone());
            at.settled();
            let pushes = at.eng.subscribe_push();
            let aside = |request: Request| {
                let (eng, b1, (tell, told)) = (at.eng.clone(), b1.clone(), std::sync::mpsc::channel());
                std::thread::spawn(move || _ = tell.send(ask(&eng, &b1, request).is_ok()));
                move || told.recv_timeout(Duration::from_secs(75)).expect("the host answers")
            };
            let changes = &at.eng.pin_changes;
            changes.numbers_hold.hold(("site".into(), "told".into()));
            let (tree_id, name) = ("site".to_owned(), "build".to_owned());
            let before = aside(if answered {
                Request::PinAnswer { tree_id, name, text: "Shipped".into(), press, working: false, done: None, of: None }
            } else {
                Request::PinSource { expected_created_at: None, expected_set_at: None, tree_id, name, ask: SourceAsk::Pause }
            });
            assert!(changes.numbers_hold.reached(75), "never read");
            let title = || {
                let set = Request::PinSet {
                    tree_id: "site".into(),
                    name: "build".into(),
                    title: Some("Ship".into()),
                    view: None,
                    data: None,
                    owner: None,
                    wide: None,
                    pictures: None,
                    look: false,
                    kind: None,
                    board: None,
                };
                // (Told by now where it can be; else it waits for those read before it.)
                let free = changes.telling.try_lock().is_ok();
                changes.pending.lock().unwrap().pushed.insert("site".into(), Pushed { at: Instant::now(), held: false, unread: false });
                let titled = aside(set);
                let early = free.then(&titled);
                changes.pending.lock().unwrap().pushed.get_mut("site").unwrap().at -= PINS_PUSHED_EVERY;
                changes.numbers_hold.let_go();
                assert!(before());
                assert_eq!(early.unwrap_or_else(&titled), !unread);
            };
            if unread {
                at.unreadable(title)
            } else {
                title()
            }
            at.settled();
            let told: Vec<String> = pushes.try_iter().filter_map(|push| if let ServerPush::PinsUpdated { pins, .. } = push { Some(pins[0].title.clone()) } else { None }).collect();
            assert_eq!(told.last().map(String::as_str), Some("Ship"), "after a press answered: {answered}, its own read failed: {unread}: {told:?}");
        }
    }

    /// A number that what was done of a pin has only once it can be written is told with the pin
    /// then: what the person is shown of it can be marked. (Fault: the list said that number and
    /// every board the one before it, so each app took its pin for behind and marked nothing.)
    #[test]
    fn a_number_given_late_is_told_with_its_pin() {
        let at = Late::new().restarted();
        let pushes = at.eng.subscribe_push();
        at.refusing("daemon_meta", "NEW.key = 'pin_number_runs'", || at.change(&agent_caller(&at.eng, "site", "b-1")));
        at.settled();
        let told: Vec<Option<u64>> = pushes.try_iter().filter_map(|push| if let ServerPush::PinsUpdated { pins, .. } = push { Some(pins[0].counted_to) } else { None }).collect();
        assert_eq!(told.last(), at.done().last().map(|(_, number)| number), "{told:?}");
    }

    /// What was done of a pin, refused again with no number to give it, asks for no push: every pin
    /// is as it was told, and pins that couldn't be read keep the minute till they are again.
    /// Numbered, and refused for another reason, it is told. (Fault: each request refused had every
    /// pin told to every app again, or read again within the second.)
    #[test]
    fn what_is_refused_again_asks_for_no_push() {
        let at = Late::new().restarted();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        let owed = || at.eng.pin_changes.pending.lock().unwrap().pushed.get("site").map(|p| (p.held, p.unread));
        let refused = || {
            let data = Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": 9 }), merge: false, look: false };
            assert!(ask(&at.eng, &b1, data).unwrap_err().contains("the disk is full"));
        };
        at.writer_asleep(|| {
            at.refusing("daemon_meta", "NEW.key = 'pin_number_runs'", || {
                at.change(&b1);
                for was in [(false, false), (true, true)] {
                    at.eng.pin_changes.pending.lock().unwrap().pushed.insert("site".into(), Pushed { at: Instant::now(), held: was.0, unread: was.1 });
                    refused();
                    assert_eq!(owed(), Some(was));
                }
            });
            at.refusing("events", "NEW.act LIKE 'pin%'", refused);
            assert_eq!(owed(), Some((true, false)), "its number told");
        });
        at.settled();
    }

    /// A mark is put on all that it is of, or on none of it and said so, wherever its reading of
    /// the database fails. (Fault: a failure partway was taken for the end of what there was, and
    /// some of a pin's changes made new again stayed seen, or a turn's end told again new.)
    #[test]
    fn a_mark_is_put_on_all_it_is_of_or_none() {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        for _ in 0..3 {
            at.change(&b1);
            at.eng.write_counted_pin_changes();
        }
        let mut lead = at.eng.db.get_agent("site", "lead").unwrap();
        (lead.state, lead.wait_state) = (AgentState::Idle, WaitState::WaitingForLead);
        at.eng.db.save_agent(&mut lead).unwrap();
        let first = event(&at.eng, "lead", EventKind::AgentIdle, "lead -> idle", serde_json::to_value(AgentState::Idle).unwrap());
        event(&at.eng, "lead", EventKind::AgentIdle, "lead -> idle (final turn text)", at.eng.correcting(&lead));
        let mark = |seqs: &[u64], seen: bool| {
            ask(&at.eng, &person("kim"), Request::ActivityMark { tree_id: "site".into(), seqs: seqs.to_vec(), seen: Some(seen), archived: None, counted_to: None, unread: None })
        };
        let ended = || list(&at.eng, &person("kim"), &[ActivityKind::Agent], false).items[0].seen;
        let changes: Vec<u64> = at.eng.db.list_events_since("site", 0, &[EventKind::PinChanged], 100).unwrap().iter().map(|ev| ev.seq).collect();
        /// Its events, the one marked last; what the mark says; and whether all of it is seen, or
        /// all of it new.
        type Marked<'a> = (&'a [u64], bool, &'a dyn Fn(bool) -> bool);
        let of: [Marked; 2] = [(&changes, false, &|seen| at.row() == (seen, 3)), (&[first], true, &|seen| ended() == seen)];
        let me = std::thread::current().id();
        for (seqs, seen, all) in of {
            for step in 1.. {
                mark(seqs, !seen).unwrap();
                let steps = Arc::new(AtomicU64::new(0));
                let counted = steps.clone();
                let stops = move || std::thread::current().id() == me && counted.fetch_add(1, Relaxed) + 1 == step;
                at.eng.db.with_conn(|c| c.progress_handler(1, Some(stops)).unwrap());
                let marked = mark(&seqs[seqs.len() - 1..], seen);
                at.eng.db.with_conn(|c| c.progress_handler(0, None::<fn() -> bool>).unwrap());
                // (Stopped at the last step of the transaction's own BEGIN or COMMIT, SQLite says
                // that it isn't done, and it is: one that begins so is ended here.)
                at.eng.db.with_conn(|c| {
                    if !c.is_autocommit() {
                        c.execute_batch("ROLLBACK").unwrap()
                    }
                });
                assert!(all(seen) || (marked.is_err() && all(!seen)), "stopped at step {step}: {marked:?}");
                if steps.load(Relaxed) < step {
                    assert!(marked.is_ok());
                    break;
                }
            }
        }
    }

    /// A pin's number is never made up where the last one can't be read: a source set then says
    /// that one's once it can be, and the next change's is past it. (Faults: the source's event
    /// with no number, which a mark takes as an older build's; the change numbered again from the
    /// run's first.)
    #[test]
    fn a_pins_number_that_cant_be_read_is_never_made_up() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.change(&b1);
        at.change(&b1);
        at.eng.write_counted_pin_changes();
        let last = at.done().last().unwrap().1;
        // (Set all the same, though what it answers with says that the pins can't be read.)
        at.unreadable(|| assert!(at.sources(&b1, at.set(&["true"])).is_err()));
        at.change(&b1);
        let done = at.done();
        let [.., source, change] = &done[..] else { panic!("{done:?}") };
        assert_eq!(*source, (EventKind::PinSourceSet, last), "{done:?}");
        assert!(change.0 == EventKind::PinChanged && change.1 > last, "{done:?}");
    }

    /// What is done of a pin's source is told in the order it was done, whatever else comes to the
    /// pin meanwhile. (Faults: a change made after the source was set counted with those before
    /// it, and gone from the list with them; a source paused told after the pin was removed.)
    #[test]
    fn a_change_after_a_pins_source_is_told_after_it() {
        use EventKind::{PinChanged, PinRemoved, PinSourceOff, PinSourceSet};
        let kim = person("kim");
        let change = Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": 9 }), merge: false, look: false };
        let remove = Request::PinRemove { tree_id: "site".into(), name: "build".into() };
        for (source, then, kinds) in
            [(None, change.clone(), [PinSourceSet, PinChanged]), (Some(SourceAsk::Pause), remove, [PinChanged, PinRemoved]), (Some(SourceAsk::Off), change, [PinSourceOff, PinChanged])]
        {
            let at = Late::new();
            let b1 = agent_caller(&at.eng, "site", "b-1");
            let first = match source {
                None => SourceAsk::Set { command: vec!["true".into()], cwd: Some(at._dir.to_string_lossy().into_owned()), every_secs: 3600, merge: false, always: false },
                Some(ask) => {
                    at.source(&b1);
                    ask
                }
            };
            let aside = |by: CallerContext, request: Request| {
                let (eng, (tell, told)) = (at.eng.clone(), std::sync::mpsc::channel());
                std::thread::spawn(move || _ = tell.send(ask(&eng, &by, request).unwrap()));
                move || told.recv_timeout(Duration::from_secs(75)).expect("the host answers")
            };
            // (Held as it is about to be told.)
            let hold = &at.eng.pin_changes.record_hold;
            hold.hold(("site".into(), "build".into()));
            let first = aside(b1, Request::PinSource { expected_created_at: None, expected_set_at: None, tree_id: "site".into(), name: "build".into(), ask: first });
            assert!(hold.reached(75), "never told");
            // (Where the pin can be changed by now, it is; else it waits for that to be told.)
            let free = at.eng.pin_writes.try_lock().is_ok();
            let then = aside(kim.clone(), then);
            if free {
                then();
                hold.let_go();
            } else {
                hold.let_go();
                then();
            }
            first();
            at.eng.write_counted_pin_changes();
            let done: Vec<EventKind> = at.done().into_iter().map(|(kind, _)| kind).collect();
            assert_eq!(done[done.len() - 2..], kinds, "{done:?}");
        }
    }

    /// A change that comes as the pins are read, after how far they are counted and before they
    /// are, is in what an app is given and not in its number: marked as far as that says, it is
    /// new still. (Fault: the two read the other way round, the change is in the number of a pin
    /// that doesn't show it, and is seen by nobody.)
    #[test]
    fn a_change_made_as_the_pins_are_read_is_not_marked_with_them() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.change(&b1);
        let hold = &at.eng.pin_changes.numbers_hold;
        hold.hold(("site".into(), String::new()));
        let (eng, (tell, told)) = (at.eng.clone(), std::sync::mpsc::channel());
        std::thread::spawn(move || {
            let _ = tell.send(ask(&eng, &person("kim"), Request::PinList { tree_id: "site".into() }));
        });
        assert!(hold.reached(75), "the pins were never read");
        at.change(&b1);
        hold.let_go();
        let Ok(Ok(ResponseData::Pins(pins))) = told.recv_timeout(Duration::from_secs(75)) else { panic!("no pins") };
        let seqs = at.page().pins_new.remove(0).seqs;
        let counted_to = Some(vec![PinCounted { name: "build".into(), to: pins[0].counted_to.unwrap() }]);
        ask(&at.eng, &person("kim"), Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to, unread: None }).unwrap();
        assert_eq!(at.row(), (false, 1));
    }

    /// A mark that comes after the changes it is of were written as an event of their own, which
    /// it can't name, is on that event: seen, or archived. One with a change in it that the
    /// person wasn't shown stays new. (Fault: the pin new again to the person who had seen it,
    /// or back in the list they had archived it from, by the minute's writer alone.)
    #[test]
    fn a_mark_that_comes_after_what_it_saw_was_written_is_on_that() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.change(&b1);
        at.change(&b1);
        let mark = at.shown(None);
        at.eng.write_counted_pin_changes();
        assert!(!at.row().0);
        mark();
        assert!(at.row().0, "seen, and new once it is written");

        at.change(&b1);
        at.change(&b1);
        let mark = at.shown(None);
        at.change(&b1);
        at.eng.write_counted_pin_changes();
        mark();
        assert!(!at.row().0, "one nobody was shown is seen with those before it");

        at.shown(None)();
        at.change(&b1);
        at.change(&b1);
        let archive = at.shown(Some(true));
        at.eng.write_counted_pin_changes();
        archive();
        let page = at.page();
        assert!(page.pins_new.is_empty() && !page.items.iter().any(|i| i.line.contains("changed")), "archived, and back in the list: {:?}", page.items);
    }

    /// Archived as far as the person was shown: another's change that came while that was on its
    /// way is in the list and new, still counted and as it is written, its pin with its dot.
    /// (Fault: it was archived with those before it, and nobody was told of it.)
    #[test]
    fn a_change_that_comes_while_its_row_is_archived_is_listed_and_new() {
        let at = Late::new();
        let (b1, lead) = (agent_caller(&at.eng, "site", "b-1"), agent_caller(&at.eng, "site", "lead"));
        at.change(&b1);
        at.change(&b1);
        let archive = at.shown(Some(true));
        at.change(&lead);
        archive();
        for written in [false, true] {
            if written {
                at.eng.write_counted_pin_changes();
            }
            let page = at.page();
            assert_eq!((page.items[0].line.as_str(), page.items[0].seen, page.items[0].archived), ("lead changed the pin “build”", false, false), "written: {written}");
            assert_eq!(page.pins_new.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["build"], "written: {written}");
        }
        at.shown(Some(true))();
        let page = at.page();
        assert!(page.pins_new.is_empty() && !page.items.iter().any(|i| i.line.contains("changed")), "{:?}", page.items);
    }

    /// The changes a late mark leaves new say when the first of them came, counted and written.
    /// (Fault: they said when the last did, for good once written.)
    #[test]
    fn changes_after_a_late_mark_are_since_the_first_of_them() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.change(&b1);
        at.change(&b1);
        let mark = at.shown(None);
        at.change(&b1);
        at.change(&b1);
        let first = {
            let mut pending = at.eng.pin_changes.pending.lock().unwrap();
            let made = &mut pending.counted.values_mut().next().unwrap().counts.made;
            let last = made.at[2];
            made.at = vec![last - 9_000, last - 5_000, last];
            last - 5_000
        };
        mark();
        assert_eq!((at.row(), at.page().items[0].since_ms), ((false, 2), first));
        at.eng.write_counted_pin_changes();
        assert_eq!((at.row(), at.page().items[0].since_ms), ((false, 2), first), "written");
    }

    /// Data that is what the pin has already is no change of it, given whole or merged: nothing
    /// is counted or told, so a pin set over and over to the same words is seen once. (Fault:
    /// each counted, the pin new to everyone each time and its dot never gone.)
    #[test]
    fn data_that_changes_nothing_counts_no_change() {
        let at = Late::new();
        let b1 = agent_caller(&at.eng, "site", "b-1");
        at.change(&b1);
        at.shown(None)();
        let pushes = at.eng.subscribe_push();
        for (data, merge) in [(serde_json::json!({ "n": 1 }), false), (serde_json::json!({ "n": 1 }), true), (serde_json::json!({}), true)] {
            ask(&at.eng, &b1, Request::PinData { tree_id: "site".into(), name: "build".into(), data, merge, look: false }).unwrap();
        }
        assert_eq!((at.row(), pushes.try_iter().filter(|p| matches!(p, ServerPush::PinNews { .. })).count()), ((true, 1), 0));
        ask(&at.eng, &b1, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": 2 }), merge: true, look: false }).unwrap();
        assert_eq!(at.row(), (false, 1));
    }

    /// A pin's changes counted when their minute has passed, the writer not yet there, are
    /// written before the next change, which begins the next minute: all of them listed.
    /// (The next change replaced them, and they were never written.)
    #[test]
    fn a_pins_changes_counted_past_their_minute_are_written_before_the_next() {
        let (eng, _dir) = test_engine();
        site(&eng);
        pin(&eng, "build");
        // (The writer said to be there, and none started: nothing but the next change can
        // write what is counted. One started woke for the push held after the first change,
        // a second on, and under load wrote the counted changes itself after the minute was
        // turned back below and before the next change: "2 times", where 4.)
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let b1 = agent_caller(&eng, "site", "b-1");
        let change = |n: u64| ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": n }), merge: false, look: false }).unwrap();
        for n in 1..=3 {
            change(n);
        }
        // (Its minute passed, and the writer, asleep till then, not yet woken.)
        if let Some(p) = eng.pin_changes.pending.lock().unwrap().counted.get_mut(&("site".to_owned(), "build".to_owned())) {
            assert_eq!(p.counts.made.len(), 2);
            p.written -= PIN_CHANGES_EVERY + Duration::from_secs(1);
        }
        change(4);
        let items = list(&eng, &person("kim"), &[ActivityKind::Pin], false).items;
        assert_eq!((items[0].line.as_str(), items[0].count), ("b-1 changed the pin “build” 4 times", 4));
    }

    /// A pin's row a person keeps unread stays so as the pin changes on: through changes
    /// counted and then written, and one written at once, however the app marks what the
    /// person looks at; till they read it, or archive it, unseen asked with it or not. (Fault:
    /// the next change written took the person's word off the row, and their next look read
    /// it.)
    #[test]
    fn a_pins_row_kept_unread_stays_so_as_the_pin_changes() {
        let (eng, _dir) = test_engine();
        site(&eng);
        pin(&eng, "build");
        // (No writer thread: what is counted is written when the test says.)
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (b1, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
        let change = |n: u64| ask(&eng, &b1, Request::PinData { tree_id: "site".into(), name: "build".into(), data: serde_json::json!({ "n": n }), merge: false, look: false }).unwrap();
        let row = |archived: bool| list(&eng, &kim, &[ActivityKind::Pin], archived).items.into_iter().next().expect("the pin's row");
        let mark = |seen: Option<bool>, archived: Option<bool>, unread: Option<bool>| {
            let seqs = row(false).seqs;
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs, seen, archived, unread, counted_to: None }).unwrap();
        };
        let look = || mark(Some(true), None, None);
        let kept = || (row(false).seen, row(false).kept_unread);
        change(1);
        change(2);
        look();
        mark(Some(false), None, Some(true));
        look();
        assert_eq!(kept(), (false, true), "while its changes are counted");
        eng.write_counted_pin_changes();
        look();
        assert_eq!(kept(), (false, true), "its changes written");
        // (Its minute passed: the next change is written at once.)
        if let Some(p) = eng.pin_changes.pending.lock().unwrap().counted.get_mut(&("site".to_owned(), "build".to_owned())) {
            p.written -= PIN_CHANGES_EVERY + Duration::from_secs(1);
        }
        change(3);
        look();
        assert_eq!(kept(), (false, true), "changed again");
        mark(Some(true), None, Some(false));
        change(4);
        eng.write_counted_pin_changes();
        assert_eq!(kept(), (false, false), "read, then changed: new, and kept so by nobody");
        look();
        assert_eq!(kept(), (true, false));
        // (Changes counted as the app listed it, and written before its Mark as Unread came:
        // one item with those it names.)
        let mark_by =
            |seqs: Vec<u64>, seen: bool| ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(seen), archived: None, unread: Some(!seen), counted_to: None }).unwrap();
        change(5);
        look();
        change(6);
        let listed = row(false).seqs;
        eng.write_counted_pin_changes();
        mark_by(listed.clone(), true);
        assert_eq!(kept(), (false, false), "read as listed, what was written since is news");
        mark_by(listed.clone(), false);
        look();
        assert_eq!(kept(), (false, true), "its changes written between the list and the mark");
        // (Read at once, or archived, by the list as it was: so are those, kept unread by
        // then. Fault: only what the list named was, and the row stayed kept unread.)
        mark_by(listed, true);
        assert_eq!(kept(), (true, false), "unread, then read, by one list");
        change(7);
        look();
        change(8);
        let listed = row(false).seqs;
        eng.write_counted_pin_changes();
        mark_by(listed.clone(), false);
        let archive = |archived: bool| {
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: listed.clone(), seen: Some(true), archived: Some(archived), unread: None, counted_to: None }).unwrap()
        };
        archive(true);
        assert_eq!((row(true).seen, row(true).kept_unread), (true, false), "unread, then archived, by one list");
        archive(false);
        assert_eq!(kept(), (true, false), "and brought back by it");
        // (Archived while changes are counted, unseen asked in the same breath: seen.)
        change(9);
        change(10);
        mark(Some(false), Some(true), Some(true));
        eng.write_counted_pin_changes();
        assert_eq!((row(true).seen, row(true).kept_unread), (true, false), "archived, it is seen");
        mark_by(row(true).seqs, false);
        assert_eq!((row(true).seen, row(true).kept_unread), (true, false), "asked unread once it is archived");
    }

    /// The next of the pins' counted changes to be taken are held, not written yet: whose they
    /// are comes on the first, and they are written once the second says so, or is gone.
    fn held_as_taken(eng: &Arc<ArmadaEngine>) -> (std::sync::mpsc::Receiver<String>, std::sync::mpsc::Sender<()>) {
        let (taken, takes) = std::sync::mpsc::channel();
        let (go, goes) = std::sync::mpsc::channel();
        *eng.pin_changes.taken.lock().unwrap() = Some(Box::new(move |pin: &str| {
            let _ = taken.send(pin.to_owned());
            let _ = goes.recv_timeout(HELD);
        }));
        (takes, go)
    }

    /// The next of people's marks to come is held before it asks for its turn: the first says
    /// it has come, and it goes on once the second says so, or is gone.
    fn held_as_it_comes(eng: &Arc<ArmadaEngine>) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (came, comes) = std::sync::mpsc::channel();
        let (go, goes) = std::sync::mpsc::channel();
        *eng.pin_changes.came.lock().unwrap() = Some(Box::new(move || {
            let _ = came.send(());
            let _ = goes.recv_timeout(HELD);
        }));
        (comes, go)
    }

    /// How long a test waits for what another thread does: past it, the test is broken.
    const HELD: Duration = Duration::from_secs(75);

    /// Pin `name`'s counted changes, as if its last event had been written `minutes` before:
    /// that event.
    fn pin_aged(eng: &Arc<ArmadaEngine>, name: &str, minutes: u32) -> Option<u64> {
        let mut pending = eng.pin_changes.pending.lock().unwrap();
        let p = pending.counted.get_mut(&("site".to_owned(), name.to_owned())).expect("the pin's changes, counted");
        p.written -= minutes * (PIN_CHANGES_EVERY + Duration::from_secs(1));
        p.last_seq
    }

    /// Pin `name`'s counted changes written, their minute passed.
    fn write_minute(eng: &Arc<ArmadaEngine>, name: &str) {
        pin_aged(eng, name, 1);
        eng.write_due(&("site".to_owned(), name.to_owned()), Instant::now());
    }

    fn change_pin(eng: &Arc<ArmadaEngine>, name: &str, n: u64) {
        change_pin_as(eng, &agent_caller(eng, "site", "b-1"), name, n);
    }

    fn change_pin_as(eng: &Arc<ArmadaEngine>, who: &CallerContext, name: &str, n: u64) {
        ask(eng, who, Request::PinData { tree_id: "site".into(), name: name.into(), data: serde_json::json!({ "n": n }), merge: false, look: false }).unwrap();
    }

    /// `does` done while the host can't write an event `when` (of `NEW`).
    fn unwritten<T>(eng: &Arc<ArmadaEngine>, when: &str, does: impl FnOnce() -> T) -> T {
        refused(eng, &format!("INSERT ON events WHEN {when}"), does)
    }

    /// `does` done while the host refuses `what` it would write.
    fn refused<T>(eng: &Arc<ArmadaEngine>, what: &str, does: impl FnOnce() -> T) -> T {
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        sql.execute_batch(&format!("CREATE TRIGGER no_room BEFORE {what} BEGIN SELECT RAISE(ABORT, 'disk full'); END")).unwrap();
        let had = does();
        sql.execute_batch("DROP TRIGGER no_room").unwrap();
        had
    }

    /// `does` done while the host can't write a pin's changes, nor read, once it has tried, which
    /// event is the pin's newest.
    fn unread(eng: &Arc<ArmadaEngine>, does: impl FnOnce()) {
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        *eng.pin_changes.taken.lock().unwrap() = Some(Box::new(move |_: &str| sql.execute_batch("ALTER TABLE activity_marks RENAME TO marks_away").unwrap()));
        unwritten(eng, "NEW.act = 'pin_changed'", does);
        rusqlite::Connection::open(eng.db.path()).unwrap().execute_batch("ALTER TABLE marks_away RENAME TO activity_marks").unwrap();
    }

    /// What `who` is shown for event `seq`: its line.
    fn shown_line(eng: &Arc<ArmadaEngine>, who: &CallerContext, seq: u64) -> String {
        let Ok(ResponseData::ActivityShown(shown)) = ask(eng, who, Request::ActivityShow { tree_id: "site".into(), seqs: vec![seq] }) else { panic!("not shown") };
        shown.items[0].item.line.clone()
    }

    /// Pin `name`'s newest event, from long ago now.
    fn newest_aged(eng: &Arc<ArmadaEngine>, name: &str) {
        eng.db.with_conn(|c| c.execute("UPDATE events SET ts = 1 WHERE seq = (SELECT MAX(seq) FROM events WHERE act_key = ?1)", [name]).unwrap());
    }

    /// The project's retention run once: what is from long ago goes.
    fn swept(eng: &ArmadaEngine) {
        assert!(eng.db.purge_retention("site", 2).unwrap().0 > 0);
    }

    /// `who` lists the pins' rows, and is given them as pin `name`'s counted changes are being
    /// written, after `then` is done; the write goes on once what this gives is called.
    fn listed_as_written(eng: &Arc<ArmadaEngine>, who: &CallerContext, name: &str, then: impl FnOnce() + Send + 'static) -> Box<dyn FnOnce()> {
        let (takes, go) = held_as_taken(eng);
        let (begun, writer) = std::sync::mpsc::channel();
        let (on, pin) = (eng.clone(), name.to_owned());
        *eng.pin_changes.made.lock().unwrap() = Some(Box::new(move || {
            begun.send(std::thread::spawn(move || write_minute(&on, &pin))).unwrap();
            takes.recv_timeout(HELD).expect("the counted changes are being written");
            then();
        }));
        assert!(changes_row(eng, who, name, false).is_some(), "{name}: not given");
        Box::new(move || {
            go.send(()).unwrap();
            writer.recv().unwrap().join().unwrap();
        })
    }

    /// `who`'s mark on events `seqs`, come and waiting for its turn, which another has.
    fn mark_waiting(eng: &Arc<ArmadaEngine>, who: &CallerContext, seqs: &[u64], mark: Marked) -> std::thread::JoinHandle<()> {
        let (comes, go) = held_as_it_comes(eng);
        let (on, who, seqs) = (eng.clone(), who.clone(), seqs.to_vec());
        let marks = std::thread::spawn(move || mark_as(&on, &who, &seqs, mark));
        comes.recv_timeout(HELD).expect("the mark comes");
        go.send(()).unwrap();
        marks
    }

    /// Pin `name`, changed by `who` as the changes of pin `other` are written: no list has had
    /// that yet.
    fn change_unlisted(eng: &Arc<ArmadaEngine>, who: &CallerContext, name: &str, n: u64) {
        static OTHER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);
        // (Two, for the first may be written at once.)
        (0..2).for_each(|_| change_pin(eng, "other", OTHER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let (takes, go) = held_as_taken(eng);
        std::thread::scope(|s| {
            s.spawn(|| write_minute(eng, "other"));
            takes.recv_timeout(HELD).expect("the other pin's are written");
            change_pin_as(eng, who, name, n);
            go.send(()).unwrap();
        });
    }

    /// The row of pin `name`'s changes in `who`'s list, or among what they archived.
    fn changes_row(eng: &Arc<ArmadaEngine>, who: &CallerContext, name: &str, archived: bool) -> Option<ActivityItem> {
        let of_pin = |i: &ActivityItem| matches!(&i.target, ActivityTarget::Pin { name: n } if n == name) && matches!(i.wording.as_deref(), Some(ActivityWording::PinChanged { .. }));
        list(eng, who, &[ActivityKind::Pin], archived).items.into_iter().find(of_pin)
    }

    /// Where that row is (archived or not), whether it is seen and kept unread, and its line.
    fn changes_stand(eng: &Arc<ArmadaEngine>, who: &CallerContext, name: &str) -> Vec<(bool, bool, bool, String)> {
        [false, true].into_iter().filter_map(|archived| changes_row(eng, who, name, archived).map(|i| (archived, i.seen, i.kept_unread, i.line))).collect()
    }

    fn mark_as(eng: &Arc<ArmadaEngine>, who: &CallerContext, seqs: &[u64], (seen, archived, unread): Marked) {
        ask(eng, who, Request::ActivityMark { tree_id: "site".into(), seqs: seqs.to_vec(), seen, archived, unread, counted_to: None }).unwrap();
    }

    /// What an app sends to mark a row: seen, archived and unread.
    type Marked = (Option<bool>, Option<bool>, Option<bool>);
    /// As the person looks at it.
    const LOOK: Marked = (Some(true), None, None);
    const UNREAD: Marked = (Some(false), None, Some(true));
    const ARCHIVE: Marked = (Some(true), Some(true), None);
    /// Unarchive.
    const BACK: Marked = (Some(true), Some(false), None);
    const READ: Marked = (Some(true), None, Some(false));

    #[test]
    fn pin_history_a_look_at_a_retired_row_covers_only_the_count_shown_on_it() {
        let at = Late::new();
        let (eng, kim) = (&at.eng, person("kim"));
        change_pin(eng, "build", 1);
        change_pin(eng, "build", 2);
        write_minute(eng, "build");
        newest_aged(eng, "build");
        change_pin(eng, "build", 3);
        let old = at.changes().unwrap();
        change_pin(eng, "build", 4);
        unwritten(eng, "NEW.act = 'pin_changed'", || swept(eng));
        let now = at.changes().unwrap();
        assert_ne!(old.seq, now.seq);
        mark_as(eng, &kim, &old.seqs, LOOK);
        assert_eq!(at.row(), (false, 1));
        eng.write_counted_pin_changes();
        assert_eq!(at.row(), (false, 1));
    }

    #[test]
    fn pin_history_counts_only_the_changes_retention_kept() {
        let at = Late::new();
        pin_written(&at.eng, "build", 1);
        newest_aged(&at.eng, "build");
        pin_written(&at.eng, "build", 2);
        swept(&at.eng);
        let run = at.eng.db.pin_run("site", "kim", "build").unwrap().unwrap();
        assert_eq!((run.total, run.unseen), (2, 2));
        assert_eq!(run.unseen_from, Some(run.from));

        // A clock correction can age a whole group in the middle of the row.
        mark_as(&at.eng, &person("kim"), &[run.head.seq], READ);
        event(&at.eng, "b-2", EventKind::PinChanged, "Grouped changes", serde_json::json!({ "name": "build", "title": "build", "count": 3 }));
        newest_aged(&at.eng, "build");
        pin_written(&at.eng, "build", 1);
        swept(&at.eng);
        let left = at.eng.db.pin_run("site", "kim", "build").unwrap().unwrap();
        assert_eq!((left.total, left.unseen), (3, 1));
        assert_eq!(left.unseen_from, Some(left.head.seq));
        assert_eq!(left.by_from, run.by_from);
    }

    #[test]
    fn pin_history_read_clears_kept_unread_on_earlier_changes_in_the_same_row() {
        let at = Late::new();
        pin_written(&at.eng, "build", 1);
        let first = at.changes().unwrap().seq;
        pin_written(&at.eng, "build", 1);
        let last = at.changes().unwrap().seq;
        let earlier = || at.eng.db.activity_row("site", "kim", first).unwrap().unwrap().kept_unread;
        mark_as(&at.eng, &person("kim"), &[last], UNREAD);
        assert!(earlier());
        mark_as(&at.eng, &person("kim"), &[last], READ);
        assert!(!earlier());
        newest_aged(&at.eng, "build");
        swept(&at.eng);
        assert!(at.changes().unwrap().seen);
    }

    #[test]
    fn pin_history_never_creates_a_local_mark_when_the_account_marks_failed_to_copy() {
        let at = Late::new();
        let first = event(&at.eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({"code": 1}));
        let second = event(&at.eng, "c-1", EventKind::AgentExited, "exited", serde_json::json!({"code": 1}));
        mark_as(&at.eng, &CallerContext::operator(), &[first], LOOK);
        let set = || ask(&at.eng, &local("jo"), Request::ActivityMark { tree_id: "site".into(), seqs: vec![second], seen: Some(true), archived: None, counted_to: None, unread: None });
        let failed = refused(&at.eng, "INSERT ON daemon_meta WHEN NEW.key = 'activity_marks_carried:jo'", set);
        assert!(failed.unwrap_err().contains("db_error"));
        set().unwrap();
        let page = list(&at.eng, &local("jo"), &[ActivityKind::Agent], false);
        assert_eq!(page.items.iter().filter(|i| i.seen).map(|i| i.seq).collect::<Vec<_>>(), [second, first]);
    }

    /// Pin `name`'s row where it is, as [`changes_stand`] says it: with one change by b-1.
    fn changed_once(name: &str) -> Vec<(bool, bool, bool, String)> {
        vec![(false, false, false, format!("b-1 changed the pin “{name}”"))]
    }

    /// A mark as the app sends it, with the number of the changes its list had, is on those and
    /// on none made since, still counted or written by then; and what a person keeps unread is
    /// theirs to read all the same. (Faults: a change nobody had shown them read or archived
    /// with the row; or a look, by its number, reading what they keep unread.)
    #[test]
    fn a_mark_by_number_is_on_what_its_list_had_and_no_more() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        // (Whether kim keeps the row unread before, their mark, and the row then: how many
        // changes are new on it, and whether they keep it unread.)
        let marks = [
            ("look", false, LOOK, 1, false),
            ("archive", false, ARCHIVE, 1, false),
            ("unread", false, UNREAD, 3, true),
            ("look-kept", true, LOOK, 3, true),
            ("read-kept", true, READ, 1, false),
            ("archive-kept", true, ARCHIVE, 1, false),
        ];
        for (what, keeps, (seen, archived, unread), new, kept) in marks {
            for written in [false, true] {
                let name = format!("{what}-{written}");
                let row = || changes_row(&eng, &kim, &name, false).expect("the pin's changes");
                pin(&eng, &name);
                change_pin(&eng, &name, 1);
                mark_as(&eng, &kim, &row().seqs, LOOK);
                change_pin(&eng, &name, 2);
                if keeps {
                    mark_as(&eng, &kim, &row().seqs, UNREAD);
                }
                let listed = row();
                change_pin(&eng, &name, 3);
                if written {
                    write_minute(&eng, &name);
                }
                let counted_to = Some(vec![PinCounted { name: name.clone(), to: listed.counted_to.unwrap() }]);
                ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: listed.seqs, seen, archived, counted_to, unread }).unwrap();
                let marked = changes_stand(&eng, &kim, &name);
                eng.write_counted_pin_changes();
                let times = if new == 1 { String::new() } else { format!(" {new} times") };
                let stands = vec![(false, false, kept, format!("b-1 changed the pin “{name}”{times}"))];
                assert_eq!((marked, changes_stand(&eng, &kim, &name)), (stands.clone(), stands), "{name}");
            }
        }
    }

    /// A mark that comes just as a pin's counted changes are written, taken from those
    /// counted and not yet in the database, is on them too, on the row they were counted on
    /// as it is on any other; and a change made while it waits is news, then and once it is
    /// written. (Faults: it found them in neither place, and archived then, the row came back
    /// as new; brought back, it went to the archive again. And the change made after it was
    /// read or archived with them, shown to nobody.)
    #[test]
    fn a_mark_that_comes_as_a_pins_counted_changes_are_written_is_on_them_too() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        let (b1, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
        // (Each on a pin of its own, seen and then changed: the mark made on that change, who
        // makes the next, and the mark that comes as it is written.)
        let marks = [("plain", LOOK, &b1, ARCHIVE), ("unread", UNREAD, &b1, ARCHIVE), ("read", UNREAD, &b1, READ), ("back", ARCHIVE, &kim, BACK)];
        let stands = marks.map(|(name, first, who, then)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let listed = changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            mark_as(&eng, &kim, &listed, LOOK);
            change_pin(&eng, name, 2);
            mark_as(&eng, &kim, &listed, first);
            change_pin_as(&eng, who, name, 3);
            // (Its minute passed, the writer takes what is counted, and goes on once the mark
            // is made and the pin has changed again, or both wait for it to.)
            let (takes, go) = held_as_taken(&eng);
            let before = pin_aged(&eng, name, 1);
            eng.ensure_pin_writer();
            takes.recv_timeout(HELD).expect("the writer takes them");
            std::thread::scope(|s| {
                let made = s.spawn(|| mark_as(&eng, &kim, &listed, then));
                until("the mark is made or waits", HELD.as_secs(), &|| made.is_finished() || eng.pin_changes.waiting() > 0);
                let changed = s.spawn(|| change_pin(&eng, name, 4));
                until("the pin has changed, or that waits", HELD.as_secs(), &|| changed.is_finished() || eng.pin_changes.waiting() > 1);
                go.send(()).unwrap();
            });
            until("the changes are written", HELD.as_secs(), &|| pin_aged(&eng, name, 0) != before);
            let counted = changes_stand(&eng, &kim, name);
            eng.write_counted_pin_changes();
            (name, counted, changes_stand(&eng, &kim, name))
        });
        // (The one change is new, before it is written and after.)
        assert_eq!(stands, marks.map(|(name, ..)| (name, changed_once(name), changed_once(name))));
    }

    /// A mark that waits for its turn is on none of the pin's changes made meanwhile, whether
    /// they are counted still when it has it, were written first with those it is on (as the
    /// daemon hands itself over), or were written at once; and on a row kept unread no less.
    /// The apps hear of them. (Faults: the mark was put on all that was counted by the time
    /// its turn came: a change was read that no list had shown, or archived with the row. And
    /// on a row kept unread it took each later change with it, as one of those kept so.)
    #[test]
    fn a_mark_that_waits_is_on_no_change_made_since_it_came() {
        let (eng, _dir) = test_engine();
        site(&eng);
        // (No writer thread: what is counted is written when the test says.)
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        let (mut stands, mut expected) = (Vec::new(), Vec::new());
        for road in ["counted", "handed-over", "at-once"] {
            for (of, kept, mark) in [("look", false, LOOK), ("archive", false, ARCHIVE), ("archive-kept", true, ARCHIVE), ("read-kept", true, READ)] {
                let name = format!("{road}-{of}");
                pin(&eng, &name);
                change_pin(&eng, &name, 1);
                let listed = changes_row(&eng, &kim, &name, false).expect("the pin's changes").seqs;
                mark_as(&eng, &kim, &listed, if kept { UNREAD } else { LOOK });
                change_pin(&eng, &name, 2);
                if road == "at-once" {
                    pin_aged(&eng, &name, 1);
                }
                let (comes, go) = held_as_it_comes(&eng);
                let told = std::thread::scope(|s| {
                    s.spawn(|| mark_as(&eng, &kim, &listed, mark));
                    comes.recv_timeout(HELD).expect("the mark comes");
                    let pushes = eng.subscribe_push();
                    change_pin(&eng, &name, 3);
                    if road == "handed-over" {
                        eng.write_counted_pin_changes();
                    }
                    go.send(()).unwrap();
                    pushes
                });
                let told = told.try_iter().any(|p| match p {
                    ServerPush::PinNews { name: n, .. } => n == name,
                    ServerPush::Event(ev) => ev.kind == EventKind::PinChanged && ev.payload["name"] == *name,
                    _ => false,
                });
                let counted = changes_stand(&eng, &kim, &name);
                eng.write_counted_pin_changes();
                stands.push((name.clone(), told, counted, changes_stand(&eng, &kim, &name)));
                expected.push((name.clone(), true, changed_once(&name), changed_once(&name)));
            }
        }
        assert_eq!(stands, expected);
    }

    /// A mark that comes while a pin's change is written at once, no list having shown it, is
    /// on the row as the person saw it and not on that change. (Fault: it was taken for one
    /// counted on the row: an agent's change that brought an archived row back, or came a
    /// minute after the last, was read or archived by a mark put on the row before it.)
    #[test]
    fn a_mark_is_on_no_change_being_written_that_no_list_had_shown() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        let marks = [("look", LOOK, LOOK), ("archive", LOOK, ARCHIVE), ("archive-counted", LOOK, ARCHIVE), ("archive-kept", UNREAD, ARCHIVE), ("read-kept", UNREAD, READ), ("back", ARCHIVE, BACK)];
        let stands = marks.map(|(name, first, then)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let listed = changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            mark_as(&eng, &kim, &listed, first);
            // (One counted on the row, which goes with it.)
            if name == "archive-counted" {
                change_pin(&eng, name, 2);
            }
            if first != ARCHIVE {
                pin_aged(&eng, name, 1);
            }
            let (takes, go) = held_as_taken(&eng);
            let (came, comes) = std::sync::mpsc::channel();
            *eng.pin_changes.came.lock().unwrap() = Some(Box::new(move || came.send(()).unwrap()));
            std::thread::scope(|s| {
                s.spawn(|| change_pin(&eng, name, 3));
                takes.recv_timeout(HELD).expect("the change is written at once");
                s.spawn(|| mark_as(&eng, &kim, &listed, then));
                comes.recv_timeout(HELD).expect("the mark comes");
                until("the mark waits for its turn", HELD.as_secs(), &|| eng.pin_changes.waiting() > 0);
                go.send(()).unwrap();
            });
            (name, changes_stand(&eng, &kim, name))
        });
        assert_eq!(stands, marks.map(|(name, ..)| (name, changed_once(name))));
    }

    /// Of two marks that undo each other, from two of a person's apps, the one that came later
    /// stands, whichever would have its turn first, and with a change made between them.
    /// (Fault: the earlier, held up, was put on after it: a row just brought back went to the
    /// archive again, for good or till its counted changes were written.)
    #[test]
    fn the_later_of_two_marks_stands_whichever_has_its_turn_first() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        let row = |name: &str| [false, true].into_iter().find_map(|archived| changes_row(&eng, &kim, name, archived)).expect("the pin's changes").seqs;
        let marks = [("back", ARCHIVE, BACK, false), ("back-changed", ARCHIVE, BACK, true), ("gone", BACK, ARCHIVE, false), ("gone-changed", BACK, ARCHIVE, true)];
        let stands = marks.map(|(name, first, then, changed)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            mark_as(&eng, &kim, &row(name), LOOK);
            change_pin(&eng, name, 2);
            if first == BACK {
                mark_as(&eng, &kim, &row(name), ARCHIVE);
            }
            let (comes, go) = held_as_it_comes(&eng);
            let (eng, kim, row) = (&eng, &kim, &row);
            std::thread::scope(|s| {
                let listed = row(name);
                s.spawn(move || mark_as(eng, kim, &listed, first));
                comes.recv_timeout(HELD).expect("the first mark comes");
                if changed {
                    change_pin(eng, name, 3);
                }
                let listed = row(name);
                let later = s.spawn(move || mark_as(eng, kim, &listed, then));
                until("the later mark is made or waits", HELD.as_secs(), &|| later.is_finished() || eng.pin_changes.waiting() > 0);
                go.send(()).unwrap();
            });
            let counted = changes_stand(eng, kim, name);
            eng.write_counted_pin_changes();
            (name, counted, changes_stand(eng, kim, name))
        });
        let expected = marks.map(|(name, _, then, changed)| {
            let stand = vec![(then == ARCHIVE, true, false, format!("b-1 changed the pin “{name}” {} times", if changed { 3 } else { 2 }))];
            (name, stand.clone(), stand)
        });
        assert_eq!(stands, expected);
    }

    /// A change someone else makes after a person archived the pin's row, within the same
    /// minute, brings the row back at once, new or as they have marked it since; what they
    /// archived stays so. Their own brings nothing back, whenever they make it. Writing what
    /// is counted moves no row and changes no dot. (Faults: the row's archive was put on every
    /// change counted by then, and the new one went with it, seen, and nobody was told; the
    /// row stayed in the archive till the change was written; the person's own change, once
    /// written, brought back what they had archived; and Mark as Unread on the row, once its
    /// changes were written, made what was archived new too.)
    #[test]
    fn a_change_counted_after_its_pins_row_was_archived_brings_it_back() {
        #[derive(Clone, Copy)]
        enum Do {
            Mark(Marked),
            /// By an agent.
            Change,
            /// By the person.
            Own,
            /// What is counted, written: its minute has passed.
            Write,
        }
        use Do::*;
        let (eng, _dir) = test_engine();
        site(&eng);
        // (No writer thread: what is counted is written when the test says.)
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        let row = |name: &str| [false, true].into_iter().find_map(|archived| changes_row(&eng, &kim, name, archived)).expect("the pin's changes").seqs;
        // (What is done to each of these pins, once changed and looked at.)
        let pins: [(&str, &[Do]); 15] = [
            ("archived", &[Change, Mark(ARCHIVE), Change]),
            ("own", &[Change, Mark(ARCHIVE), Own]),
            ("looked", &[Change, Mark(ARCHIVE), Change, Mark(LOOK)]),
            ("back", &[Change, Mark(ARCHIVE), Change, Mark(BACK)]),
            ("again", &[Change, Mark(LOOK), Change, Mark(ARCHIVE)]),
            ("gone-again", &[Change, Mark(ARCHIVE), Change, Mark(ARCHIVE)]),
            // (Nothing counted as it is archived.)
            ("none", &[Mark(ARCHIVE), Change]),
            ("none-own", &[Mark(ARCHIVE), Own]),
            ("written-own", &[Change, Mark(ARCHIVE), Write, Own]),
            ("own-then", &[Mark(ARCHIVE), Own, Change]),
            ("unread", &[Mark(ARCHIVE), Change, Mark(UNREAD)]),
            ("unread-more", &[Mark(ARCHIVE), Change, Mark(UNREAD), Change]),
            // (Brought back and made new: those archived before its last event stay as they are.)
            ("back-unread", &[Change, Mark(ARCHIVE), Write, Change, Mark(BACK), Mark(UNREAD)]),
            ("back-own-unread", &[Change, Mark(ARCHIVE), Own, Mark(BACK), Change, Mark(UNREAD)]),
            ("twice", &[Mark(ARCHIVE), Change, Change]),
        ];
        for (name, does) in pins {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let of_pin = |i: &ActivityItem| matches!(&i.target, ActivityTarget::Pin { name: n } if n == name);
            let listed: Vec<u64> = list(&eng, &kim, &[ActivityKind::Pin], false).items.into_iter().filter(of_pin).flat_map(|i| i.seqs).collect();
            mark_as(&eng, &kim, &listed, LOOK);
            for (n, what) in (2..).zip(does) {
                match what {
                    Mark(mark) => mark_as(&eng, &kim, &row(name), *mark),
                    Change => change_pin(&eng, name, n),
                    Own => change_pin_as(&eng, &kim, name, n),
                    Write => write_minute(&eng, name),
                }
            }
        }
        // (Where each row is, and all that says a row is new: the tab's count, the Pins tab's
        // marks and what `is:new` finds.)
        let stand = || {
            let page = list(&eng, &kim, &[], false);
            let mut new: Vec<String> = page.pins_new.into_iter().map(|p| p.name).collect();
            new.sort();
            (pins.map(|(name, _)| (name, changes_stand(&eng, &kim, name))), page.unseen, new, found(&search(&eng, &kim, "is:new", None).unwrap()).len())
        };
        let by_agent = |name: &str, n: u32| if n == 1 { format!("b-1 changed the pin “{name}”") } else { format!("b-1 changed the pin “{name}” {n} times") };
        let last_kims = |name: &str, n: u32| format!("The pin “{name}” was changed {n} times, last by kim");
        let rows = [
            ("archived", false, false, false, by_agent("archived", 1)),
            ("own", true, true, false, last_kims("own", 3)),
            ("looked", false, true, false, by_agent("looked", 3)),
            ("back", false, true, false, by_agent("back", 3)),
            ("again", true, true, false, by_agent("again", 3)),
            ("gone-again", true, true, false, by_agent("gone-again", 3)),
            ("none", false, false, false, by_agent("none", 1)),
            ("none-own", true, true, false, last_kims("none-own", 2)),
            ("written-own", true, true, false, last_kims("written-own", 3)),
            ("own-then", false, false, false, by_agent("own-then", 1)),
            ("unread", false, false, true, by_agent("unread", 1)),
            ("unread-more", false, false, true, by_agent("unread-more", 2)),
            ("back-unread", false, false, true, by_agent("back-unread", 1)),
            ("back-own-unread", false, false, true, "The pin “back-own-unread” was changed 3 times, last by b-1".to_owned()),
            ("twice", false, false, false, by_agent("twice", 2)),
        ];
        let mut new: Vec<String> = rows.iter().filter(|r| !r.2).map(|r| r.0.to_owned()).collect();
        new.sort();
        let expected = (rows.map(|(name, archived, seen, kept, line)| (name, vec![(archived, seen, kept, line)])), new.len() as u32, new.clone(), new.len());
        // (Before what is counted is written, and once it is.)
        let counted = stand();
        eng.write_counted_pin_changes();
        assert_eq!((counted, stand()), (expected.clone(), expected));
    }

    /// A person's look at a row, or Mark as Read, has their own changes written since their
    /// app listed it with it, up to anyone else's. (Fault: an agent's change read, the row
    /// stayed new for the person's own one after it, said to them as news.)
    #[test]
    fn a_row_read_is_not_new_for_the_persons_own_changes_since() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (b1, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
        // (Who changes each pin after its one listed change, each written before the mark.)
        let rows = [("look", LOOK, vec![&kim]), ("read", READ, vec![&kim, &kim]), ("back", BACK, vec![&kim]), ("news", LOOK, vec![&kim, &b1, &kim])];
        let stands = rows.map(|(name, mark, since)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let listed = changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            for (n, who) in (2..).zip(since) {
                pin_aged(&eng, name, 1);
                change_pin_as(&eng, who, name, n);
            }
            mark_as(&eng, &kim, &listed, mark);
            (name, changes_stand(&eng, &kim, name))
        });
        let last_kims = |name: &str, n: u32| format!("The pin “{name}” was changed {n} times, last by kim");
        let expected = [("look", true, 2), ("read", true, 3), ("back", true, 2), ("news", false, 2)];
        assert_eq!(stands, expected.map(|(name, seen, n)| (name, vec![(false, seen, false, last_kims(name, n))])));
    }

    /// Changes the host can't write are kept, with who has seen or archived what of them, and
    /// written once it can. Where only who has seen them, or keeps them unread, can't be, the
    /// change is written with that or not at all, and once; and an Archive, which can't be
    /// either, is refused. (Faults: they were gone, from Activity and for good, and the person's
    /// Archive was said to be done; so was a change that is written at once.)
    #[test]
    fn changes_that_cant_be_written_are_kept_with_what_people_marked_of_them() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, kim) = (agent_caller(&eng, "site", "lead"), person("kim"));
        let row = |name: &str| [false, true].into_iter().find_map(|archived| changes_row(&eng, &kim, name, archived)).expect("the pin's changes").seqs;
        for name in ["counted", "at-once", "looked", "seen", "unread"] {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            mark_as(&eng, &kim, &row(name), if name == "unread" { UNREAD } else { LOOK });
        }
        for name in ["seen", "unread"] {
            change_pin(&eng, name, 2);
        }
        mark_as(&eng, &kim, &row("seen"), LOOK);
        // (b-1's change, which kim sees, and the lead's, which no one has.)
        for name in ["counted", "looked"] {
            change_pin(&eng, name, 2);
            mark_as(&eng, &kim, &row(name), LOOK);
            change_pin_as(&eng, &lead, name, 3);
        }
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        sql.execute_batch(
            "CREATE TRIGGER no_room BEFORE INSERT ON events WHEN NEW.act = 'pin_changed' AND (NEW.handle = 'lead' OR NEW.act_key = 'at-once') BEGIN SELECT RAISE(ABORT, 'disk full'); END;
             CREATE TRIGGER no_mark BEFORE INSERT ON activity_marks WHEN (SELECT act_key FROM events WHERE seq = NEW.seq) IN ('seen', 'unread') BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .unwrap();
        let archive = |name: &str| ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: row(name), seen: Some(true), archived: Some(true), unread: None, counted_to: None }).is_ok();
        let archived = ["counted", "seen", "unread"].map(archive);
        pin_aged(&eng, "at-once", 1);
        change_pin(&eng, "at-once", 2);
        // (While the Archive writes, kim looks at the lead's change, and b-1 makes another.)
        let listed = row("looked");
        let (takes, go) = held_as_taken(&eng);
        std::thread::scope(|s| {
            let made = s.spawn(|| archive("looked"));
            takes.recv_timeout(HELD).expect("the Archive writes what is counted");
            let (came, comes) = std::sync::mpsc::channel();
            *eng.pin_changes.came.lock().unwrap() = Some(Box::new(move || came.send(()).unwrap()));
            s.spawn(|| mark_as(&eng, &kim, &listed, LOOK));
            comes.recv_timeout(HELD).expect("the look comes");
            change_pin(&eng, "looked", 4);
            go.send(()).unwrap();
            assert!(made.join().unwrap());
        });
        let stand = || ["counted", "at-once", "looked", "seen", "unread"].map(|name| changes_stand(&eng, &kim, name));
        let events = || ["seen", "unread"].map(|name| sql.query_row("SELECT COUNT(*) FROM events WHERE act = 'pin_changed' AND act_key = ?1", [name], |r| r.get::<_, i64>(0)).unwrap());
        let (kept, before) = (stand(), events());
        sql.execute_batch("DROP TRIGGER no_room; DROP TRIGGER no_mark").unwrap();
        for name in ["counted", "at-once", "looked", "seen", "unread"] {
            write_minute(&eng, name);
        }
        let written = stand();
        let news = |line: &str| vec![(false, false, false, line.to_owned())];
        let twice = |name: &str, seen: bool| vec![(false, seen, !seen, format!("b-1 changed the pin “{name}” 2 times"))];
        let counted = vec![(true, true, false, "The pin “counted” was changed 3 times, last by lead".to_owned())];
        let rows = [counted, news("b-1 changed the pin “at-once”"), news("b-1 changed the pin “looked”"), twice("seen", true), twice("unread", false)];
        assert_eq!((archived, kept, before, written, events()), ([true, false, false], rows.clone(), [1, 1], rows, [2, 2]));
    }

    /// A change that can't be written as it is made is on its pin's row till it is: back in
    /// Activity, new, where the person had archived it, but for their own; and where nothing
    /// was counted since the pin's last, long written, but not on one from before its source
    /// was set. A look at the row from before it is not on it. (Faults: it was in the archive
    /// with the row, or on none, till its minute was up; or read before anyone could see it.)
    #[test]
    fn a_change_that_cant_be_written_is_on_its_pins_row_till_it_is() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (agent, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
        let names = ["archived", "own", "late-look", "long-ago", "sourced"];
        let [_, own, looked, _, _] = names.map(|name| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let listed = changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            mark_as(&eng, &kim, &listed, if matches!(name, "archived" | "own") { ARCHIVE } else { LOOK });
            listed
        });
        event(&eng, "b-1", EventKind::PinSourceSet, "b-1 set the source", serde_json::json!({ "name": "sourced", "title": "sourced", "command": ["make"], "every_secs": 60 }));
        // (As their minute passes, or the daemon starts again.)
        for name in ["long-ago", "sourced"] {
            eng.pin_changes.pending.lock().unwrap().counted.remove(&("site".to_owned(), name.to_owned()));
        }
        ["own", "late-look"].iter().for_each(|name| _ = pin_aged(&eng, name, 1));
        let before = list(&eng, &kim, &[], false).unseen;
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        sql.execute_batch("CREATE TRIGGER no_room BEFORE INSERT ON events WHEN NEW.act = 'pin_changed' BEGIN SELECT RAISE(ABORT, 'disk full'); END").unwrap();
        for name in names {
            change_pin_as(&eng, if name == "own" { &kim } else { &agent }, name, 2);
        }
        // (A look at the row as it was before is on none of it.)
        mark_as(&eng, &kim, &looked, LOOK);
        mark_as(&eng, &kim, &own, UNREAD);
        let stand = || (names.map(|name| changes_stand(&eng, &kim, name)), list(&eng, &kim, &[], false).unseen - before);
        let kept = stand();
        sql.execute_batch("DROP TRIGGER no_room").unwrap();
        for name in names {
            write_minute(&eng, name);
        }
        let own = vec![(true, true, false, "The pin “own” was changed 2 times, last by kim".to_owned())];
        let rows = |sourced| [changed_once("archived"), own.clone(), changed_once("late-look"), changed_once("long-ago"), sourced];
        assert_eq!((kept, stand()), ((rows(Vec::new()), 3), (rows(changed_once("sourced")), 4)));
    }

    /// A row that is back with a change the host couldn't write is kept unread as any other: what
    /// the person looks at reads it neither before the change is written nor after, till they
    /// read it or archive it. (Fault: the event it was on was archived, so Mark as Unread was put
    /// on nothing and said it was done, and the next look read the row.)
    #[test]
    fn a_row_back_with_a_change_that_cant_be_written_is_kept_unread() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        let found = [("kept", None), ("read", Some(READ)), ("archived", Some(ARCHIVE))].map(|(name, then)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let row = |archived| changes_row(&eng, &kim, name, archived).expect("the pin's changes").seqs;
            mark_as(&eng, &kim, &row(false), ARCHIVE);
            unwritten(&eng, "NEW.act = 'pin_changed'", || change_pin(&eng, name, 2));
            mark_as(&eng, &kim, &row(false), UNREAD);
            let looked = || {
                mark_as(&eng, &kim, &row(false), LOOK);
                changes_stand(&eng, &kim, name).into_iter().map(|(archived, seen, kept, _)| (archived, seen, kept)).collect::<Vec<_>>()
            };
            let waiting = looked();
            if let Some(then) = then {
                mark_as(&eng, &kim, &row(false), then);
                if then == ARCHIVE {
                    // A later command can name the archived row by number.
                    mark_as(&eng, &kim, &row(true), UNREAD);
                    let archived = changes_row(&eng, &kim, name, true).unwrap();
                    assert!(archived.seen && !archived.kept_unread, "marking an archived change unread while its write is pending");
                    mark_as(&eng, &kim, &archived.seqs, (Some(false), Some(false), Some(true)));
                    assert!(changes_row(&eng, &kim, name, false).unwrap().kept_unread);
                    mark_as(&eng, &kim, &row(false), ARCHIVE);
                }
            }
            write_minute(&eng, name);
            (waiting, if name == "archived" { changes_stand(&eng, &kim, name).into_iter().map(|(archived, seen, kept, _)| (archived, seen, kept)).collect() } else { looked() })
        });
        let kept = vec![(false, false, true)];
        assert_eq!(found, [(kept.clone(), kept.clone()), (kept.clone(), vec![(false, true, false)]), (kept, vec![(true, true, false)])]);
    }

    /// A pin whose row the person keeps unread in Activity is new to them on Agent Pins till
    /// they look at it there, and again once someone else changes it, counted or written; their
    /// own change makes it no news. The row stays new all along. So it is for a pin whose pinning
    /// they keep unread. (Fault: every list said the pin was new after they had looked at it, so
    /// its dot came back each time and the app told the host again.)
    #[test]
    fn a_pin_kept_unread_in_activity_is_new_till_looked_at_and_when_it_changes() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        // (Which pins are new to kim as a list says, and the row of the one: seen, kept unread.)
        let row = |page: &ActivityPage, name: &str| {
            page.items.iter().find(|i| matches!(&i.target, ActivityTarget::Pin { name: n } if n == name)).map(|i| (i.seqs.clone(), (i.seen, i.kept_unread))).expect("the pin's row")
        };
        let new = |name: &str| {
            let page = list(&eng, &kim, &[ActivityKind::Pin], false);
            assert_eq!(row(&page, name).1, (false, true), "{name}: its row is kept unread");
            page.pins_new.into_iter().find(|p| p.name == name)
        };
        // (As the app does once the pin was on screen a moment.)
        let look = |name: &str| {
            let p = new(name).expect("the pin is new");
            let counted_to = p.counted_to.map(|to| vec![PinCounted { name: p.name, to }]);
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: p.seqs, seen: Some(true), archived: None, unread: None, counted_to }).unwrap();
            [new(name).is_some(), new(name).is_some()]
        };
        let found = ["pinned", "changed"].map(|name| {
            pin(&eng, name);
            if name == "changed" {
                change_pin(&eng, name, 1);
            }
            let page = list(&eng, &kim, &[ActivityKind::Pin], false);
            page.pins_new.iter().filter(|p| p.name == name).for_each(|p| mark_as(&eng, &kim, &p.seqs, LOOK));
            mark_as(&eng, &kim, &row(&page, name).0, UNREAD);
            let mut again = vec![look(name)];
            if name == "changed" {
                change_pin(&eng, name, 2);
                again.push(look(name));
                write_minute(&eng, name);
                again.push([new(name).is_some(), new(name).is_some()]);
                change_pin_as(&eng, &kim, name, 3);
                again.push([new(name).is_some(), new(name).is_some()]);
                write_minute(&eng, name);
                again.push([new(name).is_some(), new(name).is_some()]);
                pin_aged(&eng, name, 1);
                change_pin(&eng, name, 4);
                again.push(look(name));
            }
            again
        });
        assert_eq!(found, [vec![[false; 2]], vec![[false; 2]; 6]]);
    }

    /// A pin's changes are its own: none is the next one's by its name. Where they can't be
    /// written as it is removed, they wait, its removal after them, and no pin is made by that
    /// name till they are. (Fault: written later, after the next was pinned, they were its news,
    /// under the old one's title.)
    #[test]
    fn a_removed_pins_changes_are_never_the_next_ones_by_its_name() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (b1, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
        let again = || {
            let (tree_id, name, title, data) = ("site".to_owned(), "build".to_owned(), Some("build".to_owned()), Some(serde_json::json!({ "n": 0 })));
            ask(&eng, &b1, Request::PinSet { tree_id, name, title, view: Some(a_view()), data, owner: None, wide: None, pictures: None, look: false, kind: None, board: None }).is_ok()
        };
        // (What Activity has of it, in order: changes one after another as one.)
        let told = || {
            let kinds = [EventKind::PinAdded, EventKind::PinRemoved, EventKind::PinChanged];
            let mut told: Vec<EventKind> = eng.db.list_events_since("site", 0, &kinds, 100).unwrap().into_iter().map(|ev| ev.kind).collect();
            told.dedup();
            told
        };
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        change_pin(&eng, "build", 2);
        let refused = unwritten(&eng, "NEW.act = 'pin_changed'", || {
            ask(&eng, &b1, Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
            !again()
        });
        assert!(refused && again());
        change_pin(&eng, "build", 3);
        use EventKind::{PinAdded, PinChanged, PinRemoved};
        assert_eq!(told(), [PinAdded, PinChanged, PinRemoved, PinAdded, PinChanged]);
        assert_eq!(changes_stand(&eng, &kim, "build"), changed_once("build"));
    }

    /// An agent's answer changes the pin it was given on, and is told of that one: never of the
    /// next by its name, also where it can't be written at once. (Fault: the pin removed and
    /// another made between the answer and its telling, that one was news, under the old
    /// one's title.)
    #[test]
    fn an_answer_is_told_of_the_pin_it_was_given_on_and_never_of_the_next_by_its_name() {
        let answered = [false, true].map(|fails| {
            let (eng, _dir) = test_engine();
            site(&eng);
            eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
            let (b1, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
            pin(&eng, "build");
            let mut pressed = eng.db.get_pin("site", "build").unwrap().expect("the pin");
            pressed.title = "Old build".into();
            pressed.presses.push(olo_armada_proto::PinPress { id: "press-1".into(), action: "go".into(), by: "kim".into(), at: now_ms(), ..Default::default() });
            eng.db.save_pin(&pressed).unwrap();
            let replace = || {
                ask(&eng, &b1, Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
                pin(&eng, "build");
            };
            let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
            if fails {
                sql.execute_batch("CREATE TRIGGER no_room BEFORE INSERT ON events WHEN NEW.act = 'pin_changed' BEGIN SELECT RAISE(ABORT, 'disk full'); END").unwrap();
            }
            let (saved, is_saved) = std::sync::mpsc::channel();
            let (go, goes) = std::sync::mpsc::channel::<()>();
            *eng.pin_changes.changed.lock().unwrap() = Some(Box::new(move || {
                let _ = saved.send(());
                let _ = goes.recv_timeout(HELD);
            }));
            std::thread::scope(|s| {
                let answer = Request::PinAnswer { tree_id: "site".into(), name: "build".into(), text: "Done".into(), press: None, working: false, done: None, of: None };
                let answers = s.spawn(|| ask(&eng, &b1, answer).unwrap());
                is_saved.recv_timeout(HELD).expect("the answer is saved");
                // (Removed before it is told of, where it can be.)
                let first = eng.pin_writes.try_lock().is_ok();
                if first {
                    replace();
                }
                go.send(()).unwrap();
                answers.join().unwrap();
                if fails {
                    sql.execute_batch("DROP TRIGGER no_room").unwrap();
                }
                if !first {
                    replace();
                }
            });
            eng.write_counted_pin_changes();
            let stands = changes_stand(&eng, &kim, "build");
            stands
        });
        assert_eq!(answered, [Vec::new(), Vec::new()]);
    }

    /// A mark on a pin's row is on the person's own changes too where no list has had them,
    /// up to the first by anyone else, as they are written, and where they can't be, then or
    /// after. (Fault: taken to be written, their own was one with the next agent's: both were
    /// new to them.)
    #[test]
    fn a_mark_is_on_the_persons_own_changes_among_those_no_list_has_had() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        // (Archived where they can't be written, the mark is refused.)
        let marks = [("look", LOOK), ("archive", ARCHIVE), ("look-unwritten", LOOK), ("look-after-unwritten", LOOK)];
        let stands = marks.map(|(name, mark)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let row = || changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            mark_as(&eng, &kim, &row(), LOOK);
            change_pin(&eng, name, 2);
            let listed = row();
            // (Theirs, then b-1's, counted as another pin's are written.)
            (2..4).for_each(|n| change_pin(&eng, "other", n));
            let (takes, go) = held_as_taken(&eng);
            std::thread::scope(|s| {
                s.spawn(|| write_minute(&eng, "other"));
                takes.recv_timeout(HELD).expect("the other pin's are written");
                change_pin_as(&eng, &kim, name, 3);
                change_pin(&eng, name, 4);
                go.send(()).unwrap();
            });
            let fails = name.ends_with("unwritten");
            if fails {
                sql.execute_batch("CREATE TRIGGER no_room BEFORE INSERT ON events WHEN NEW.act = 'pin_changed' BEGIN SELECT RAISE(ABORT, 'disk full'); END").unwrap();
            }
            // (The mark comes as this pin's own are, or after.)
            let (takes, go) = held_as_taken(&eng);
            std::thread::scope(|s| {
                let written = s.spawn(|| write_minute(&eng, name));
                takes.recv_timeout(HELD).expect("the pin's changes are written");
                if name.contains("after") {
                    go.send(()).unwrap();
                    written.join().unwrap();
                    mark_as(&eng, &kim, &listed, mark);
                    return;
                }
                s.spawn(|| mark_as(&eng, &kim, &listed, mark));
                until("the mark waits for its turn", HELD.as_secs(), &|| eng.pin_changes.waiting() > 0);
                go.send(()).unwrap();
            });
            let marked = changes_stand(&eng, &kim, name);
            if fails {
                sql.execute_batch("DROP TRIGGER no_room").unwrap();
            }
            eng.write_counted_pin_changes();
            (name, marked, changes_stand(&eng, &kim, name))
        });
        assert_eq!(stands, marks.map(|(name, _)| (name, changed_once(name), changed_once(name))));
    }

    /// A mark that comes while changes are being written is on what the lists had shown, and
    /// on none counted since the writing began: no list has that till it ends, and one is
    /// read. So also where it is another pin's changes that are written, and where the mark
    /// comes once they are, an older change of the pin shown by its reference or not; and the
    /// person's own among them are no news to them. (Fault: the change was read, or archived,
    /// before anyone could see it.)
    #[test]
    fn a_mark_is_on_no_change_counted_while_others_are_written() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        let marks = [
            ("look", LOOK, LOOK),
            ("archive", LOOK, ARCHIVE),
            ("archive-kept", UNREAD, ARCHIVE),
            ("read-kept", UNREAD, READ),
            ("look-own", LOOK, LOOK),
            ("archive-own", LOOK, ARCHIVE),
            ("look-beside", LOOK, LOOK),
            ("archive-beside", LOOK, ARCHIVE),
            ("look-after-beside", LOOK, LOOK),
            ("archive-after-beside", LOOK, ARCHIVE),
            ("look-own-beside", LOOK, LOOK),
            ("archive-own-beside", LOOK, ARCHIVE),
            ("look-after-shown-beside", LOOK, LOOK),
            ("archive-after-shown-beside", LOOK, ARCHIVE),
        ];
        let stands = marks.map(|(name, first, then)| {
            pin(&eng, name);
            let row = || changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            // (One written a minute before those the row is of.)
            let older = name.contains("shown").then(|| {
                change_pin(&eng, name, 9);
                pin_aged(&eng, name, 1);
                row()
            });
            change_pin(&eng, name, 1);
            mark_as(&eng, &kim, &row(), first);
            change_pin(&eng, name, 2);
            let listed = row();
            let writes = if name.ends_with("beside") { "other" } else { name };
            if writes == "other" {
                (2..4).for_each(|n| change_pin(&eng, "other", n));
            }
            let (takes, go) = held_as_taken(&eng);
            let (came, comes) = std::sync::mpsc::channel();
            std::thread::scope(|s| {
                let written = s.spawn(|| write_minute(&eng, writes));
                takes.recv_timeout(HELD).expect("the counted changes are written");
                if name.contains("own") {
                    change_pin_as(&eng, &kim, name, 3);
                }
                change_pin(&eng, name, 4);
                if name.contains("after") {
                    go.send(()).unwrap();
                    written.join().unwrap();
                    if let Some(seqs) = older {
                        ask(&eng, &kim, Request::ActivityShow { tree_id: "site".into(), seqs }).unwrap();
                    }
                    mark_as(&eng, &kim, &listed, then);
                    return;
                }
                *eng.pin_changes.came.lock().unwrap() = Some(Box::new(move || came.send(()).unwrap()));
                s.spawn(|| mark_as(&eng, &kim, &listed, then));
                comes.recv_timeout(HELD).expect("the mark comes");
                until("the mark waits for its turn", HELD.as_secs(), &|| eng.pin_changes.waiting() > 0);
                go.send(()).unwrap();
            });
            let counted = changes_stand(&eng, &kim, name);
            eng.write_counted_pin_changes();
            (name, counted, changes_stand(&eng, &kim, name))
        });
        assert_eq!(stands, marks.map(|(name, ..)| (name, changed_once(name), changed_once(name))));
        // (A list read since has it: a look is on it as on any other.)
        let row = || changes_row(&eng, &kim, "look", false).expect("the pin's changes");
        mark_as(&eng, &kim, &row().seqs, LOOK);
        ["look", "other"].iter().for_each(|name| (5..7).for_each(|n| change_pin(&eng, name, n)));
        mark_as(&eng, &kim, &row().seqs, LOOK);
        let (takes, go) = held_as_taken(&eng);
        std::thread::scope(|s| {
            s.spawn(|| write_minute(&eng, "other"));
            takes.recv_timeout(HELD).expect("the counted changes are written");
            change_pin(&eng, "look", 7);
            go.send(()).unwrap();
        });
        let new = !row().seen;
        mark_as(&eng, &kim, &row().seqs, LOOK);
        let counted = row().seen;
        eng.write_counted_pin_changes();
        assert_eq!((new, counted, row().seen), (true, true, true));
    }

    /// A reference copied from a pin's row while changes are counted on it shows that row once
    /// they are written: who changed the pin last, under what title and when, whatever comes
    /// after; and to an agent that may not see who did, its own change. (Fault: it showed the
    /// change before them, another's, under the old title.)
    #[test]
    fn a_reference_copied_while_changes_are_counted_shows_them_once_written() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, b1, kim, sam) = (agent_caller(&eng, "site", "lead"), agent_caller(&eng, "site", "b-1"), person("kim"), person("sam"));
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        let row = || changes_row(&eng, &kim, "build", false).expect("the pin's changes");
        mark_as(&eng, &kim, &row().seqs, LOOK);
        let title = Some("Nightly build".to_owned());
        ask(&eng, &sam, Request::PinSet { tree_id: "site".into(), name: "build".into(), title, view: None, data: None, owner: None, wide: None, pictures: None, look: false, kind: None, board: None })
            .unwrap();
        let copied = olo_armada_proto::activity::reference("site", "Site", &row(), None);
        let seq: u64 = copied.rsplit(' ').next().unwrap().parse().unwrap();
        let shown = || {
            [&kim, &lead, &b1].map(|who| {
                let Ok(ResponseData::ActivityShown(showing)) = ask(&eng, who, Request::ActivityShow { tree_id: "site".into(), seqs: vec![seq] }) else { panic!("not shown") };
                showing.items.into_iter().next().map(|i| (i.item.line, i.item.by, i.item.person, i.item.at_ms, i.item.since_ms, i.item.seq))
            })
        };
        let counted = shown();
        eng.write_counted_pin_changes();
        let written = shown();
        change_pin(&eng, "build", 2);
        let since = shown();
        let lines = counted.clone().map(|i| i.map(|(line, by, person, ..)| (line, by, person)));
        let said = |line: &str, by: Option<&str>, person: Option<&str>| Some((line.to_owned(), by.map(str::to_owned), person.map(str::to_owned)));
        let expected = [
            said("sam changed the pin “Nightly build”", None, Some("sam")),
            said("The pin “Nightly build” was changed 2 times, last by sam", None, Some("sam")),
            said("b-1 changed the pin “build”", Some("b-1"), None),
        ];
        assert_eq!((lines, &written, &since), (expected, &counted, &counted));
    }

    /// So does a reference to a pin that was removed before the host could write those changes:
    /// what was on the row as it was copied, and none that came after, before they are written
    /// and after. (Fault: till they were, it showed the change before them, another's, under the
    /// old title.)
    #[test]
    fn a_reference_to_a_pin_removed_before_its_changes_were_written_shows_them() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (b1, kim, sam) = (agent_caller(&eng, "site", "b-1"), person("kim"), person("sam"));
        let found = ["shown", "not-shown"].map(|name| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let row = || changes_row(&eng, &kim, name, false).expect("the pin's changes");
            mark_as(&eng, &kim, &row().seqs, LOOK);
            let title = Some("Nightly build".to_owned());
            let retitle = Request::PinSet { tree_id: "site".into(), name: name.into(), title, view: None, data: None, owner: None, wide: None, pictures: None, look: false, kind: None, board: None };
            let mut seqs = row().seqs;
            ask(&eng, &sam, retitle).unwrap();
            if name == "shown" {
                seqs = row().seqs;
            }
            change_pin(&eng, name, 2);
            let shown = || shown_line(&eng, &kim, seqs[0]);
            unwritten(&eng, "NEW.act = 'pin_changed'", || ask(&eng, &b1, Request::PinRemove { tree_id: "site".into(), name: name.into() }).unwrap());
            let waiting = shown();
            write_minute(&eng, name);
            (waiting, shown())
        });
        let both = |line: &str| (line.to_owned(), line.to_owned());
        assert_eq!(found, [both("sam changed the pin “Nightly build”"), both("b-1 changed the pin “not-shown”")]);
    }

    /// A mark is on a change counted as another pin's are written once a person was given the
    /// pin's row with it, by a list or `show`. What an agent is given is no person's, nor is
    /// the row given to one who lists something else. (Fault: any of those let a person's
    /// look, or their Archive, take a change that nobody had seen.)
    #[test]
    fn a_mark_takes_only_the_changes_a_person_was_given() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let [lead, b1, c1] = ["lead", "b-1", "c-1"].map(|handle| agent_caller(&eng, "site", handle));
        let (kim, sam) = (person("kim"), person("sam"));
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        let show = |who: &CallerContext, seqs: &[u64]| ask(&eng, who, Request::ActivityShow { tree_id: "site".into(), seqs: seqs.to_vec() }).unwrap();
        // (Who changes the pin, and what is read before kim's mark: b-1 may not see the lead's
        // change, and is given its own alone.)
        type Reads<'a> = &'a dyn Fn(&[u64]);
        let reads: [(&str, &CallerContext, &str, Reads); 4] = [
            ("its-own-shown", &lead, "lead", &|seqs| _ = show(&b1, seqs)),
            ("all-to-the-lead", &b1, "b-1", &|_| _ = list(&eng, &lead, &[], false)),
            ("jobs-to-an-agent", &b1, "b-1", &|_| _ = list(&eng, &c1, &[ActivityKind::Job], false)),
            ("jobs-to-its-maker", &sam, "sam", &|_| _ = list(&eng, &sam, &[ActivityKind::Job], false)),
        ];
        let stands = [("look", LOOK), ("archive", ARCHIVE)].map(|(marks, mark)| {
            reads.map(|(case, maker, _, read)| {
                let name = &format!("{case}-{marks}");
                pin(&eng, name);
                change_pin(&eng, name, 1);
                let row = |who: &CallerContext| changes_row(&eng, who, name, false).expect("the pin's changes").seqs;
                let listed = row(&kim);
                mark_as(&eng, &kim, &listed, LOOK);
                mark_as(&eng, &sam, &row(&sam), LOOK);
                change_unlisted(&eng, maker, name, 2);
                read(&listed);
                mark_as(&eng, &kim, &listed, mark);
                let kept = changes_stand(&eng, &kim, name);
                // (Given to kim now, by `show` or the list, it is read by a look.)
                let given = if marks == "look" { listed } else { changes_row(&eng, &kim, name, false).map_or(listed, |i| i.seqs) };
                _ = show(&kim, &given);
                mark_as(&eng, &kim, &given, LOOK);
                let seen = changes_row(&eng, &kim, name, false).map(|i| i.seen);
                (kept, seen)
            })
        });
        let news = ["look", "archive"].map(|marks| reads.map(|(case, _, who, _)| (vec![(false, false, false, format!("{who} changed the pin “{case}-{marks}”"))], Some(true))));
        assert_eq!(stands, news);
    }

    /// However many changes two agents make by turns, they wait as one event, after a person's
    /// own before them, though no list has had them. (Fault: each was an event of its own.)
    #[test]
    fn changes_made_by_turns_wait_as_few_events() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (makers, kim) = (["b-1", "lead"].map(|handle| agent_caller(&eng, "site", handle)), person("kim"));
        for name in ["other", "build"] {
            pin(&eng, name);
            change_pin(&eng, name, 1);
        }
        mark_as(&eng, &kim, &changes_row(&eng, &kim, "build", false).expect("the pin's changes").seqs, LOOK);
        change_unlisted(&eng, &kim, "build", 2);
        (10..50).for_each(|n| change_pin_as(&eng, &makers[(n % 2) as usize], "build", n));
        write_minute(&eng, "build");
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        let events: i64 = sql.query_row("SELECT COUNT(*) FROM events WHERE act = 'pin_changed' AND act_key = 'build'", [], |r| r.get(0)).unwrap();
        // (The first change, kim's own and the forty; those are news to kim.)
        let news = vec![(false, false, false, "The pin “build” was changed 40 times, last by lead".to_owned())];
        assert_eq!((events, changes_stand(&eng, &kim, "build")), (3, news));
    }

    /// What a person's answer read of a pin's changes is given them with it, by a list with
    /// the pin's row, `show`, or a list of something else that says the pin is new, whatever
    /// became of the pin as the answer was made. Their look or Archive takes those, and none
    /// anyone else made since; and a reference to the row shows those, once written. (Faults:
    /// what was changed or written before the answer was given left what they had read new to
    /// them, or their own change after it, and out of what a reference to the row shows.)
    #[test]
    fn a_person_is_given_what_their_answer_read_whatever_comes_before_it() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, kim, sam) = (agent_caller(&eng, "site", "lead"), person("kim"), person("sam"));
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        let show = |who: &CallerContext, seq: u64| {
            let Ok(ResponseData::ActivityShown(shown)) = ask(&eng, who, Request::ActivityShow { tree_id: "site".into(), seqs: vec![seq] }) else { panic!("not shown") };
            shown.items.into_iter().next().map(|i| i.item.line)
        };
        // (How sam is given the change no list had, on event `seq`'s row.)
        type Given<'a> = &'a dyn Fn(&str, u64) -> bool;
        let ways: [(&str, Given); 3] = [
            ("listed", &|name, _| changes_row(&eng, &sam, name, false).is_some()),
            ("shown", &|_, seq| show(&sam, seq).is_some()),
            ("new", &|name, seq| list(&eng, &sam, &[ActivityKind::Job], false).pins_new.iter().any(|p| p.name == name && p.seqs.contains(&seq))),
        ];
        type Comes = fn(&Arc<ArmadaEngine>, &str);
        // (What comes before it is, who made what no list had, sam's mark, and how the row is to
        // sam then: seen or not, and its line.)
        type Case<'a> = (&'a str, &'a [(&'a str, &'a CallerContext)], Marked, Comes, (bool, &'a str));
        let (by_kim, by_lead) = (("kim", &kim), ("lead", &lead));
        let read = (true, "The pin “it” was changed 2 times, last by kim");
        let comes: [Case; 5] = [
            ("nothing", &[by_kim], LOOK, |_, _| {}, read),
            // (Written so, it is an event the mark isn't on: still new.)
            ("written", &[by_kim], LOOK, |eng, name| write_minute(eng, name), (false, "kim changed the pin “it”")),
            ("not-written", &[by_kim], LOOK, |eng, name| unwritten(eng, "NEW.act = 'pin_changed'", || write_minute(eng, name)), read),
            ("changed", &[by_lead], ARCHIVE, |eng, name| change_pin(eng, name, 3), (false, "b-1 changed the pin “it”")),
            (
                "own-and-changed",
                &[by_kim],
                LOOK,
                |eng, name| {
                    change_pin_as(eng, &person("sam"), name, 3);
                    change_pin(eng, name, 4);
                },
                (false, "b-1 changed the pin “it”"),
            ),
        ];
        let (mut found, mut expected) = (Vec::new(), Vec::new());
        for (way, given) in ways {
            for (what, makers, mark, comes, stands) in &comes {
                let name = format!("{way}-{what}");
                pin(&eng, &name);
                change_pin(&eng, &name, 1);
                let row = changes_row(&eng, &sam, &name, false).expect("the pin's changes").seqs;
                mark_as(&eng, &sam, &row, LOOK);
                change_unlisted(&eng, makers[0].1, &name, 2);
                makers[1..].iter().for_each(|(_, who)| change_pin_as(&eng, who, &name, 5));
                let (on, pin, comes) = (eng.clone(), name.clone(), *comes);
                *eng.pin_changes.made.lock().unwrap() = Some(Box::new(move || comes(&on, &pin)));
                assert!(given(&name, row[0]), "{name}: not given");
                mark_as(&eng, &sam, &row, *mark);
                write_minute(&eng, &name);
                let shows = show(&lead, row[0]).expect("the row copied").replace(&name, "it");
                let row: Vec<_> = changes_stand(&eng, &sam, &name).into_iter().map(|(archived, seen, _, line)| (archived, seen, line.replace(&name, "it"))).collect();
                expected.push((name.clone(), format!("The pin “it” was changed {} times, last by {}", makers.len() + 1, makers[makers.len() - 1].0), vec![(false, stands.0, stands.1.to_owned())]));
                found.push((name, shows, row));
            }
        }
        assert_eq!(found, expected);
    }

    /// A person given a pin's row as the changes on it are being written has had them: their
    /// look or Archive takes those, written or not in the end, and a reference to the row shows
    /// them. A mark that came before they were given the row takes none. (Fault: the changes
    /// stayed new after the mark, which said nothing of it.)
    #[test]
    fn a_row_given_as_its_changes_are_written_is_marked_with_them() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, kim, sam) = (agent_caller(&eng, "site", "lead"), person("kim"), person("sam"));
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        let cases = [("look", LOOK), ("archive", ARCHIVE), ("look-unwritten", LOOK), ("archive-unwritten", ARCHIVE), ("archive-before", ARCHIVE)];
        let found = cases.map(|(name, mark)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let row = changes_row(&eng, &sam, name, false).expect("the pin's changes").seqs;
            mark_as(&eng, &sam, &row, LOOK);
            change_unlisted(&eng, &kim, name, 2);
            if name.ends_with("-unwritten") {
                unwritten(&eng, "NEW.act = 'pin_changed'", || listed_as_written(&eng, &sam, name, || {})());
                mark_as(&eng, &sam, &row, mark);
            } else {
                let (marks, marked) = std::sync::mpsc::channel();
                let marking = {
                    let (eng, sam, row) = (eng.clone(), sam.clone(), row.clone());
                    move || marks.send(mark_waiting(&eng, &sam, &row, mark)).unwrap()
                };
                let written = if name == "archive-before" {
                    listed_as_written(&eng, &sam, name, marking)
                } else {
                    let written = listed_as_written(&eng, &sam, name, || {});
                    marking();
                    written
                };
                written();
                marked.recv().unwrap().join().unwrap();
            }
            write_minute(&eng, name);
            let line = |line: &str| line.replace(name, "it");
            let stands: Vec<_> = changes_stand(&eng, &sam, name).into_iter().map(|(archived, seen, _, said)| (archived, seen, line(&said))).collect();
            (name, line(&shown_line(&eng, &lead, row[0])), stands)
        });
        let both = || "The pin “it” was changed 2 times, last by kim".to_owned();
        let expected = cases.map(|(name, _)| match name {
            "archive-before" => (name, both(), vec![(false, false, "kim changed the pin “it”".to_owned())]),
            _ => (name, both(), vec![(name.starts_with("archive"), true, both())]),
        });
        assert_eq!(found, expected);
    }

    /// However often the host can't write a pin's changes, nor read which event is its newest,
    /// what it keeps of the events they were on doesn't grow, and is gone once it reads that
    /// again, for a list or as it tries once more. (Fault: the same event was kept once more each
    /// time, and every mark on the project's pins went through them all.)
    #[test]
    fn a_host_that_fails_again_and_again_keeps_the_event_changes_were_on_once() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let sam = person("sam");
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        change_pin(&eng, "build", 2);
        let kept = || eng.pin_changes.pending.lock().unwrap().counted[&("site".to_owned(), "build".to_owned())].were_on.len();
        let tries = |n: u32| {
            unread(&eng, || write_minute(&eng, "build"));
            let unknown = kept();
            if n % 2 == 0 {
                unwritten(&eng, "NEW.act = 'pin_changed'", || write_minute(&eng, "build"));
            } else {
                assert!(changes_row(&eng, &sam, "build", false).is_some());
            }
            (unknown, kept())
        };
        let found: Vec<_> = (0..10).map(tries).collect();
        assert_eq!(found, [(1, 0); 10]);
    }

    /// A reference to a pin's row shows none of its counted changes that no one was given on that
    /// row: not one an answer read and left out, or read and failed before it was given, whether
    /// or not others were being written as it was made; nor one made after the last answer.
    /// (Fault: the agent told to look at the row by a reference was shown a change that nobody
    /// had seen on it.)
    #[test]
    fn a_reference_shows_no_change_that_no_one_was_given_on_its_row() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, sam) = (agent_caller(&eng, "site", "lead"), person("sam"));
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        let cases = ["unlisted-left-out", "unlisted-failed", "left-out", "failed", "given-before"];
        let found = cases.map(|name| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let row = changes_row(&eng, &sam, name, false).expect("the pin's changes").seqs;
            mark_as(&eng, &sam, &row, LOOK);
            if name.starts_with("unlisted") {
                change_unlisted(&eng, &sam, name, 2);
            } else if name != "given-before" {
                change_pin_as(&eng, &sam, name, 2);
            }
            if name.ends_with("left-out") {
                // (Their own change is no news to them: a list of the jobs doesn't say it.)
                let (on, pin) = (eng.clone(), name.to_owned());
                *eng.pin_changes.made.lock().unwrap() = Some(Box::new(move || write_minute(&on, &pin)));
                assert!(list(&eng, &sam, &[ActivityKind::Job], false).pins_new.iter().all(|p| !p.seqs.contains(&row[0])));
            } else if name.ends_with("failed") {
                // (As where the database fails it after it has read the pins.)
                let mut answer = eng.begin_answer();
                assert!(eng.pin_run_now("site", "sam", name, Some(&mut answer)).unwrap().is_some());
                write_minute(&eng, name);
                drop(answer);
            } else {
                change_pin(&eng, name, 2);
                assert!(changes_row(&eng, &sam, name, false).is_some());
                change_pin(&eng, name, 3);
                write_minute(&eng, name);
            }
            shown_line(&eng, &lead, row[0]).replace(name, "it")
        });
        assert_eq!(found, cases.map(|name| if name == "given-before" { "b-1 changed the pin “it” 2 times" } else { "b-1 changed the pin “it”" }));
    }

    /// A reference to a pin's row shows the changes a person was given on it also while the host
    /// can't say so in their events, once it can, and once the daemon has handed itself over,
    /// whatever else it can't write. (Faults: refused once, that was forgotten, and the
    /// reference left out what they had seen for good; kept, it was left out till written; and
    /// one that never could be kept every other pin's from being.)
    #[test]
    fn a_reference_shows_what_was_given_though_the_host_couldnt_say_so_at_first() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, kim, sam) = (agent_caller(&eng, "site", "lead"), person("kim"), person("sam"));
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        // (Pin `name`'s next change given to sam on the row before it, as it is written or just
        // after: that row.)
        let give = |name: &str| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let row = changes_row(&eng, &sam, name, false).expect("the pin's changes").seqs[0];
            change_unlisted(&eng, &kim, name, 2);
            if name == "as-written" {
                listed_as_written(&eng, &sam, name, || {})();
            } else {
                let (on, pin) = (eng.clone(), name.to_owned());
                *eng.pin_changes.made.lock().unwrap() = Some(Box::new(move || write_minute(&on, &pin)));
                assert!(changes_row(&eng, &sam, name, false).is_some());
            }
            row
        };
        let handed_over = || {
            eng.write_counted_pin_changes();
            *eng.pin_changes.pending.lock().unwrap() = Waiting::default();
            // (The first of a minute, so its next are counted.)
            change_pin(&eng, "other", 1);
        };
        let says = "UPDATE OF payload_json ON events";
        let found = ["written-before", "as-written", "handed-over", "beside-refused"].map(|name| {
            let line = |row: u64| shown_line(&eng, &lead, row).replace(name, "it");
            if name == "beside-refused" {
                refused(&eng, &format!("{says} WHEN NEW.act_key = 'never'"), || {
                    give("never");
                    let row = give(name);
                    let then = line(row);
                    handed_over();
                    (then, line(row))
                })
            } else {
                let (row, then) = refused(&eng, says, || {
                    let row = give(name);
                    (row, line(row))
                });
                if name == "handed-over" {
                    handed_over();
                }
                (then, line(row))
            }
        });
        let both = || "The pin “it” was changed 2 times, last by kim".to_owned();
        assert_eq!(found, std::array::from_fn(|_| (both(), both())));
    }

    /// References are followed while another program is writing to the host's database, however
    /// many there are and whatever the host still has to write. (Fault: each waited for that to
    /// end, five seconds at a time or for minutes, to write another pin's changes first.)
    #[test]
    fn references_are_followed_while_the_database_is_being_written() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, kim, sam) = (agent_caller(&eng, "site", "lead"), person("kim"), person("sam"));
        for name in ["other", "build"] {
            pin(&eng, name);
            change_pin(&eng, name, 1);
        }
        for n in 2..=25 {
            change_pin(&eng, "build", n);
            write_minute(&eng, "build");
        }
        change_unlisted(&eng, &kim, "build", 26);
        refused(&eng, "UPDATE OF payload_json ON events", || {
            let on = eng.clone();
            *eng.pin_changes.made.lock().unwrap() = Some(Box::new(move || write_minute(&on, "build")));
            assert!(changes_row(&eng, &sam, "build", false).is_some());
        });
        // (Each but the newest: what was given on it is looked for.)
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        let mut rows: Vec<u64> = sql
            .prepare("SELECT seq FROM events WHERE act = 'pin_changed' AND act_key = 'build' ORDER BY seq")
            .unwrap()
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .map(|r| r.unwrap() as u64)
            .collect();
        rows.pop();
        sql.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (done, does) = std::sync::mpsc::channel();
        let (on, asked) = (eng.clone(), rows.clone());
        std::thread::spawn(move || {
            let _ = done.send(ask(&on, &lead, Request::ActivityShow { tree_id: "site".into(), seqs: asked }));
        });
        let shown = does.recv_timeout(HELD).expect("the references are followed while the database is being written");
        sql.execute_batch("ROLLBACK").unwrap();
        let Ok(ResponseData::ActivityShown(shown)) = shown else { panic!("not shown") };
        assert_eq!(shown.items.iter().map(|i| i.item.seq).collect::<HashSet<u64>>(), rows.into_iter().collect());
    }

    /// Changes counted on a row that the project's retention takes are on a list still, whether
    /// that was the pin's only one or an older one is left (written as the clock was behind):
    /// written then, or with the pin's next change where the host couldn't, though it couldn't
    /// read which is left either; and its next change is, where none was counted. An answer that
    /// read the row before, and ends after, changes nothing of that. (Fault: they were on none,
    /// nor was any made since, for up to a minute.)
    #[test]
    fn changes_counted_on_a_row_retention_takes_stay_on_a_list() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (kim, sam) = (person("kim"), person("sam"));
        let cases = [
            "written-then",
            "written-next",
            "none-counted",
            "older-left",
            "older-left-unwritten",
            "older-left-answered",
            "older-left-unread",
            "older-left-unread-answered",
            "older-left-restarted-answered",
            "older-left-part-written-answered",
        ];
        let found = cases.map(|name| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let gone = || swept(&eng);
            let refuse = |does: &dyn Fn()| unwritten(&eng, "NEW.act = 'pin_changed'", does);
            if name.starts_with("older-left") {
                change_pin(&eng, name, 2);
                write_minute(&eng, name);
                newest_aged(&eng, name);
                match name {
                    // (The daemon started since, and couldn't read which event these are on.)
                    "older-left-restarted-answered" => {
                        eng.pin_changes.pending.lock().unwrap().counted.clear();
                        unread(&eng, || change_pin(&eng, name, 3));
                    }
                    "older-left-part-written-answered" => {
                        change_pin_as(&eng, &sam, name, 30);
                        change_pin(&eng, name, 3);
                    }
                    _ => change_pin(&eng, name, 3),
                }
                match name {
                    "older-left" => gone(),
                    "older-left-unwritten" => refuse(&gone),
                    "older-left-unread" => unread(&eng, || swept(&eng)),
                    // (So too as an answer that has read the row is made: it is given a row that
                    // is gone.)
                    _ => {
                        let on = eng.clone();
                        *eng.pin_changes.made.lock().unwrap() = Some(Box::new(move || match name {
                            "older-left-answered" => unwritten(&on, "NEW.act = 'pin_changed'", || swept(&on)),
                            // (Sam's own is written, and b-1's is tried again.)
                            "older-left-part-written-answered" => {
                                unwritten(&on, "NEW.act = 'pin_changed' AND NEW.handle = 'b-1'", || swept(&on));
                                unread(&on, || write_minute(&on, name));
                            }
                            _ => unread(&on, || swept(&on)),
                        }));
                        assert!(changes_row(&eng, &sam, name, false).is_some());
                    }
                }
            } else {
                newest_aged(&eng, name);
                if name != "none-counted" {
                    // (The daemon started since: nothing says when that was written.)
                    eng.pin_changes.pending.lock().unwrap().counted.clear();
                    refuse(&|| {
                        change_pin(&eng, name, 2);
                        if name == "written-next" {
                            gone();
                        }
                    });
                }
                if name != "written-next" {
                    gone();
                }
            }
            let line = || changes_row(&eng, &kim, name, false).map(|i| i.line.replace(name, "it"));
            let then = line();
            change_pin(&eng, name, 4);
            (then, line())
        });
        let times = |n: u32| Some(if n == 1 { "b-1 changed the pin “it”".to_owned() } else { format!("b-1 changed the pin “it” {n} times") });
        let expected = cases.map(|name| match name {
            "written-then" => (times(1), times(2)),
            "written-next" => (None, times(2)),
            "none-counted" => (None, times(1)),
            "older-left-part-written-answered" => {
                let of_both = |n: u32| Some(format!("The pin “it” was changed {n} times, last by b-1"));
                (of_both(3), of_both(4))
            }
            _ => (times(2), times(3)),
        });
        assert_eq!(found, expected);
    }

    /// A person's Archive of a pin's row takes the changes counted on it also where the
    /// project's retention takes the row's event as the Archive has its turn. (Fault: it was put
    /// on nothing and said it was done, and the change came back as new.)
    #[test]
    fn an_archive_takes_what_was_counted_on_a_row_retention_takes_meanwhile() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        newest_aged(&eng, "build");
        // (The daemon started since: its next change is written at once, but for that refusal.)
        eng.pin_changes.pending.lock().unwrap().counted.clear();
        unwritten(&eng, "NEW.act = 'pin_changed'", || change_pin(&eng, "build", 2));
        let row = changes_row(&eng, &kim, "build", false).expect("the pin's changes");
        let (sweeps, swept) = std::sync::mpsc::channel();
        let on = eng.clone();
        *eng.pin_changes.turned.lock().unwrap() = Some(Box::new(move || {
            let sweep = {
                let on = on.clone();
                std::thread::spawn(move || on.db.purge_retention("site", 2).unwrap().0)
            };
            // (It takes the event once the Archive has had its turn.)
            until("retention waits for its turn", HELD.as_secs(), &|| on.pin_changes.waiting() > 0);
            sweeps.send(sweep).unwrap();
        }));
        mark_as(&eng, &kim, &row.seqs, ARCHIVE);
        assert_eq!(swept.recv().unwrap().join().unwrap(), 1);
        let archived = changes_stand(&eng, &kim, "build");
        change_pin(&eng, "build", 3);
        assert_eq!(row.line, "b-1 changed the pin “build” 2 times");
        // (The change is written once the event it was counted on is gone: a run of its own.)
        assert_eq!((archived, changes_stand(&eng, &kim, "build")), (vec![(true, true, false, "b-1 changed the pin “build”".to_owned())], changed_once("build")));
    }

    /// A person's look at a pin's row, or their Archive of it, takes the changes they had there
    /// also where the project's retention takes the row's event, an older one is left, and the
    /// host can't write the changes just then: whether the mark comes before that or after, and
    /// though they were given the row as it went, with nothing to say which event it was on but
    /// their own list. A look takes the older one too, which they saw on the same row. On a row
    /// they keep unread it takes nothing, not even once retention has the older one as well.
    /// And a look at a row whose only event went still takes them, on no event till the host can
    /// write them. (Fault: the mark was put
    /// on nothing and said it was done, and the changes stayed new; or a look took them and left
    /// the older one, with all of them, new, as when that event went while the look was made.)
    #[test]
    fn a_mark_takes_what_was_on_a_row_retention_takes_though_it_couldnt_be_written_then() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (b1, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
        pin(&eng, "other");
        change_pin(&eng, "other", 1);
        let cases = [
            ("archive-waits", ARCHIVE),
            ("look-waits", LOOK),
            ("archive-after", ARCHIVE),
            ("look-after", LOOK),
            ("look-after-all-new", LOOK),
            ("look-after-kept-unread", LOOK),
            ("look-after-kept-unread-gone", LOOK),
            ("look-after-alone", LOOK),
            ("look-after-unsure-all-new", LOOK),
            ("look-meanwhile-all-new", LOOK),
            ("archive-given", ARCHIVE),
            ("archive-given-restarted", ARCHIVE),
        ];
        let found = cases.map(|(name, mark)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            // (How the older one is to them.)
            if !name.ends_with("-all-new") {
                let had = if name.contains("-kept-unread") { UNREAD } else { LOOK };
                mark_as(&eng, &kim, &changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs, had);
            }
            if !name.ends_with("-alone") {
                change_pin(&eng, name, 2);
                write_minute(&eng, name);
            }
            newest_aged(&eng, name);
            let refused_then = move |on: &Arc<ArmadaEngine>| match name {
                // (Nor could it read which event is left.)
                "look-after-unsure-all-new" => unread(on, || swept(on)),
                _ => unwritten(on, "NEW.act = 'pin_changed'", || swept(on)),
            };
            match name {
                "archive-given" => change_unlisted(&eng, &b1, name, 3),
                // (The daemon started since, and couldn't read which event this is on.)
                "archive-given-restarted" => {
                    eng.pin_changes.pending.lock().unwrap().counted.clear();
                    unread(&eng, || change_pin(&eng, name, 3));
                }
                _ => change_pin(&eng, name, 3),
            }
            let given = name.contains("-given");
            if given {
                let on = eng.clone();
                *eng.pin_changes.made.lock().unwrap() = Some(Box::new(move || refused_then(&on)));
            }
            // (Of the event that goes alone, whether they had seen the older one or not.)
            let row = changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            assert_eq!(row.len(), 1);
            if name.ends_with("-waits") {
                let (marks, marked) = std::sync::mpsc::channel();
                let (on, who, seqs) = (eng.clone(), kim.clone(), row.clone());
                *eng.pin_changes.taken.lock().unwrap() = Some(Box::new(move |_: &str| marks.send(mark_waiting(&on, &who, &seqs, mark)).unwrap()));
                // (Its turn comes once the host can write again.)
                let (go, goes) = std::sync::mpsc::channel::<()>();
                *eng.pin_changes.turned.lock().unwrap() = Some(Box::new(move || {
                    let _ = goes.recv_timeout(HELD);
                }));
                refused_then(&eng);
                go.send(()).unwrap();
                marked.recv().unwrap().join().unwrap();
            } else if name.contains("-meanwhile") {
                // (Retention comes when the look has read the row and is on nothing yet.)
                let (sweeps, sweep) = std::sync::mpsc::channel();
                let on = eng.clone();
                *eng.pin_changes.looks.lock().unwrap() = Some(Box::new(move || {
                    let sweeping = on.clone();
                    sweeps.send(std::thread::spawn(move || refused_then(&sweeping))).unwrap();
                    until("retention waits for its turn", HELD.as_secs(), &|| on.pin_changes.waiting() > 0);
                }));
                mark_as(&eng, &kim, &row, mark);
                sweep.recv().unwrap().join().unwrap();
            } else {
                if !given {
                    refused_then(&eng);
                }
                mark_as(&eng, &kim, &row, mark);
            }
            if name.ends_with("-gone") {
                // (Retention takes the older one too, and the host can write the rest by then.)
                newest_aged(&eng, name);
                swept(&eng);
            } else if name.ends_with("-alone") {
                write_minute(&eng, name);
            }
            let stands = || changes_stand(&eng, &kim, name).into_iter().map(|(archived, seen, _, line)| (archived, seen, line.replace(name, "it"))).collect::<Vec<_>>();
            let marked = stands();
            change_pin(&eng, name, 4);
            (name, marked, stands())
        });
        let times = |n: u32| if n == 1 { "b-1 changed the pin “it”".to_owned() } else { format!("b-1 changed the pin “it” {n} times") };
        let expected = cases.map(|(name, _)| match name {
            "look-after-kept-unread-gone" => (name, vec![(false, false, times(1))], vec![(false, false, times(2))]),
            "look-after-kept-unread" => (name, vec![(false, false, times(2))], vec![(false, false, times(3))]),
            "look-after-alone" => (name, vec![(false, true, times(1))], vec![(false, false, times(1))]),
            _ => (name, vec![(name.starts_with("archive"), true, times(2))], vec![(false, false, times(1))]),
        });
        assert_eq!(found, expected);
    }

    /// A list has every change of a pin's row also where the project's retention comes to take
    /// the row's event between two lists of it, and a look at the row it gave is on them all.
    /// (Fault: retention took the event while a list had its turn. That list read the pin's
    /// older event and left out the changes counted on the one another list had read.)
    #[test]
    fn a_list_has_all_a_row_says_though_retention_comes_as_it_reads() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (kim, sam) = (person("kim"), person("sam"));
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        change_pin(&eng, "build", 2);
        write_minute(&eng, "build");
        newest_aged(&eng, "build");
        // (The daemon started since, and couldn't read which event the next change is on.)
        eng.pin_changes.pending.lock().unwrap().counted.clear();
        unread(&eng, || change_pin(&eng, "build", 3));
        let (sweeps, sweep) = std::sync::mpsc::channel();
        let on = eng.clone();
        *eng.pin_changes.lists.lock().unwrap() = Some(Box::new(move || {
            std::thread::scope(|s| s.spawn(|| assert!(changes_row(&on, &sam, "build", false).is_some())).join().unwrap());
            // (One more has its turn till the answer is made: a page leaves out an item whose
            // event goes before the page says it.)
            let ((has, had), (made, ends)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
            *on.pin_changes.made.lock().unwrap() = Some(Box::new(move || made.send(()).unwrap()));
            let more = on.clone();
            std::thread::spawn(move || {
                let _turn = more.pin_changes.list_turn();
                has.send(()).unwrap();
                let _ = ends.recv_timeout(HELD);
            });
            had.recv_timeout(HELD).expect("one more list has its turn");
            let sweeping = on.clone();
            sweeps.send(std::thread::spawn(move || unwritten(&sweeping, "NEW.act = 'pin_changed'", || swept(&sweeping)))).unwrap();
            until("retention waits for its turn", HELD.as_secs(), &|| on.pin_changes.waiting() > 0);
        }));
        let row = changes_row(&eng, &kim, "build", false).expect("the pin's changes");
        sweep.recv().unwrap().join().unwrap();
        mark_as(&eng, &kim, &row.seqs, LOOK);
        let times = |n: u32| format!("b-1 changed the pin “build” {n} times");
        assert_eq!((row.line, changes_stand(&eng, &kim, "build")), (times(3), vec![(false, true, false, times(2))]));
    }

    /// A pin made again by the name of one removed is another: what the earlier one's changes are
    /// to a person stays as it is, also where the clock was set back before the pin was made
    /// again, and the project's retention takes its row's event and leaves theirs. A look at the
    /// row takes its own changes alone, and its next are on a row of their own. (Fault: the
    /// earlier pin's changes were read by that look, which no list had shown there, and the
    /// later one's were counted with them.)
    #[test]
    fn a_look_at_a_pin_made_again_takes_nothing_of_the_earlier_one() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (b1, kim) = (agent_caller(&eng, "site", "b-1"), person("kim"));
        let rows = || list(&eng, &kim, &[ActivityKind::Pin], false).items.into_iter().map(|i| (i.seen, i.line)).collect::<Vec<_>>();
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        let earlier = changes_row(&eng, &kim, "build", false).expect("the earlier pin's changes").seqs[0];
        ask(&eng, &b1, Request::PinRemove { tree_id: "site".into(), name: "build".into() }).unwrap();
        pin(&eng, "build");
        change_pin(&eng, "build", 2);
        eng.db.with_conn(|c| c.execute("UPDATE events SET ts = 1 WHERE act_key = 'build' AND seq > ?1", [earlier as i64]).unwrap());
        change_pin(&eng, "build", 3);
        let row = changes_row(&eng, &kim, "build", false).expect("the pin's changes");
        unwritten(&eng, "NEW.act = 'pin_changed'", || swept(&eng));
        mark_as(&eng, &kim, &row.seqs, LOOK);
        // (Both times it was made are listed still. What was removed between them went.)
        let made = || (false, "b-1 pinned “build”".to_owned());
        let changed = |seen: bool| (seen, "b-1 changed the pin “build”".to_owned());
        assert_eq!((row.line.as_str(), rows()), ("b-1 changed the pin “build” 2 times", vec![made(), made()]));
        write_minute(&eng, "build");
        assert_eq!(rows(), [changed(true), made(), made()]);
        change_pin(&eng, "build", 4);
        assert_eq!(rows(), [changed(false), made(), made()]);
        let Ok(ResponseData::ActivityShown(shown)) = ask(&eng, &kim, Request::ActivityShow { tree_id: "site".into(), seqs: vec![earlier] }) else { panic!("not shown") };
        assert_eq!((shown.items[0].item.seen, shown.items[0].item.line.as_str()), (false, "b-1 changed the pin “build”"));
    }

    /// A pin's row stays to a person what they made it where the project's retention takes its
    /// newest event and an older one is left (the clock was set back between them): read,
    /// archived or kept unread, and new where they made it nothing. (Fault: those marks went with
    /// the event, and the row they had read or archived was back as new.)
    #[test]
    fn a_row_stays_as_it_was_marked_when_retention_takes_its_newest_event() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        // (How the older one was to them, the mark on the row since, and how that is after:
        // archived, seen, kept unread.)
        let cases = [
            ("new", None, None, (false, false, false)),
            ("read", None, Some(LOOK), (false, true, false)),
            ("read-kept", Some(UNREAD), Some(READ), (false, true, false)),
            ("archived", Some(LOOK), Some(ARCHIVE), (true, true, false)),
            ("archived-back", Some(ARCHIVE), Some(LOOK), (false, true, false)),
            ("kept", Some(LOOK), Some(UNREAD), (false, false, true)),
            ("archived-kept", Some(ARCHIVE), Some(UNREAD), (false, false, true)),
        ];
        let stood = cases.map(|(name, older, mark, _)| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let row = || changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            older.into_iter().for_each(|older| mark_as(&eng, &kim, &row(), older));
            change_pin(&eng, name, 2);
            write_minute(&eng, name);
            mark.into_iter().for_each(|mark| mark_as(&eng, &kim, &row(), mark));
            newest_aged(&eng, name);
            swept(&eng);
            (name, changes_stand(&eng, &kim, name).into_iter().map(|(archived, seen, kept, _)| (archived, seen, kept)).collect::<Vec<_>>())
        });
        assert_eq!(stood, cases.map(|(name, _, _, is)| (name, vec![is])));
    }

    /// The apps hear of a pin's counted changes as its row first has any, and as it says
    /// another title or another's name, which a search finds it by; of more of the same,
    /// nothing. (Fault: a search open on the new title or changer didn't have the pin till
    /// its minute was up.)
    #[test]
    fn apps_hear_of_a_counted_change_that_its_row_says_anew() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (b1, sam) = (agent_caller(&eng, "site", "b-1"), person("sam"));
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        let pushes = eng.subscribe_push();
        let rename = Request::PinSet {
            tree_id: "site".into(),
            name: "build".into(),
            title: Some("Nightly".into()),
            view: None,
            data: None,
            owner: None,
            wide: None,
            pictures: None,
            look: false,
            kind: None,
            board: None,
        };
        let mut n = 1;
        let mut data = |who: &CallerContext| {
            n += 1;
            change_pin_as(&eng, who, "build", n);
        };
        let mut heard = Vec::new();
        for step in ["b-1", "b-1", "renamed", "b-1", "sam", "sam", "b-1", "b-1"] {
            match step {
                "renamed" => _ = ask(&eng, &b1, rename.clone()).unwrap(),
                "sam" => data(&sam),
                _ => data(&b1),
            }
            heard.push((step, pushes.try_iter().filter(|p| matches!(p, ServerPush::PinNews { name, .. } if name == "build")).count()));
        }
        assert_eq!(heard, [("b-1", 1), ("b-1", 0), ("renamed", 1), ("b-1", 0), ("sam", 1), ("sam", 0), ("b-1", 1), ("b-1", 0)]);
    }

    /// Where the host can't read who has a row archived, an agent's change after an Archive
    /// still brings it back at once. (Fault: that was taken for no one having it so, and the
    /// change stayed in the archive till its minute was up.)
    #[test]
    fn a_row_comes_back_where_who_archived_it_cant_be_read() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        let listed = changes_row(&eng, &kim, "build", false).expect("the pin's changes").seqs;
        // (A mark whose person can't be read as words: who has archived the event is an error.)
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        sql.execute("INSERT INTO activity_marks(seq, person, tree_id, seen_at, archived) VALUES(?1, x'ff', 'site', 1, 1)", [listed[0] as i64]).unwrap();
        mark_as(&eng, &kim, &listed, ARCHIVE);
        change_pin(&eng, "build", 2);
        assert_eq!(changes_stand(&eng, &kim, "build"), changed_once("build"));
    }

    /// The account's marks carried over to a person of this computer are theirs on what is
    /// counted too: the account's own change to a row it had archived, no news to the
    /// account, brings the row back for them at once, whether made before their app was first
    /// used or after; and what the account had seen counted is seen. (Fault: who has a row
    /// archived was kept from before, and the change stayed in their archive till its minute
    /// was up.)
    #[test]
    fn marks_carried_over_are_on_what_is_counted_too() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (account, kim) = (CallerContext::operator(), local("kim"));
        let row = |name: &str| changes_row(&eng, &account, name, false).expect("the pin's changes").seqs;
        for (name, mark) in [("before", ARCHIVE), ("after", ARCHIVE), ("seen", LOOK)] {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            mark_as(&eng, &account, &row(name), mark);
        }
        change_pin(&eng, "seen", 2);
        mark_as(&eng, &account, &row("seen"), LOOK);
        change_pin_as(&eng, &account, "before", 2);
        let _first_use = list(&eng, &kim, &[], false);
        change_pin_as(&eng, &account, "after", 2);
        let stand = |who: &CallerContext| ["before", "after", "seen"].map(|name| changes_stand(&eng, who, name));
        let counted = (stand(&kim), stand(&account));
        eng.write_counted_pin_changes();
        let me = eng.user_name.clone();
        let back = |name: &str| vec![(false, false, false, format!("{me} changed the pin “{name}”"))];
        let gone = |name: &str| vec![(true, true, false, format!("The pin “{name}” was changed 2 times, last by {me}"))];
        let seen = vec![(false, true, false, "b-1 changed the pin “seen” 2 times".to_owned())];
        let expected = ([back("before"), back("after"), seen.clone()], [gone("before"), gone("after"), seen]);
        assert_eq!((counted, (stand(&kim), stand(&account))), (expected.clone(), expected));
    }

    /// A pin's row says who changed it last, under what title and when, and is found and
    /// counted by that, while the change is counted as once it is written. (Fault: its line
    /// named the new changer, while its who, its time and its title were the last written
    /// change's: `who:` with the changer it named didn't find it, `when:today` missed a change
    /// made just after midnight, and it was "since" a time later than its own.)
    #[test]
    fn a_pins_row_is_of_its_newest_change_counted_or_written() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (kim, sam) = (person("kim"), person("sam"));
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        let listed = changes_row(&eng, &kim, "build", false).expect("the pin's changes").seqs;
        mark_as(&eng, &kim, &listed, LOOK);
        // (Made and written two days ago, and changed now: by sam, who names it anew.)
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        let two_days = 172_800_000;
        let old = now_ms() - two_days;
        sql.execute("UPDATE events SET ts = ?2, payload_json = json_set(payload_json, '$.first_ms', ?2, '$.last_ms', ?2) WHERE seq = ?1", rusqlite::params![listed[0] as i64, old]).unwrap();
        let from = now_ms();
        let title = Some("Nightly build".to_owned());
        ask(&eng, &sam, Request::PinSet { tree_id: "site".into(), name: "build".into(), title, view: None, data: None, owner: None, wide: None, pictures: None, look: false, kind: None, board: None })
            .unwrap();
        let to = now_ms();
        // (In a time zone where it is noon: no midnight falls between the change and the search.)
        let noon = 43_200 - to.div_euclid(1000).rem_euclid(86_400);
        let finds = |text: &str| {
            let find = ActivityFind::parse(text, to, |_| noon).unwrap();
            let request = Request::ActivitySearch {
                tree_id: "site".into(),
                find,
                kinds: vec![ActivityKind::Pin],
                archived: false,
                before_seq: None,
                limit: 0,
                news_after: None,
                sort: None,
                skip: 0,
                counts: true,
                fresh: Vec::new(),
            };
            let Ok(ResponseData::Activity(page)) = ask(&eng, &kim, request) else { panic!("no page") };
            page
        };
        let changed = |page: &ActivityPage| page.items.iter().filter(|i| i.count == 1 && i.line.contains("changed the pin")).count();
        let stand = || {
            let page = list(&eng, &kim, &[ActivityKind::Pin], false);
            let row = page.items.into_iter().find(|i| i.line.contains("changed the pin")).expect("the pin's changes");
            let mut by = finds("who:sam").counts.expect("the whole history's counts").by;
            by.sort();
            (
                (row.line, row.by, row.person, row.known_by, (from..=to).contains(&row.at_ms), row.since_ms <= row.at_ms),
                ["who:sam", "who:b-1", "when:today", "Nightly"].map(|text| changed(&finds(text))),
                by,
            )
        };
        let counted = stand();
        eng.write_counted_pin_changes();
        // (Written two days late: it says when it was made still.)
        sql.execute("UPDATE events SET ts = ts + ?2 WHERE seq > ?1 AND act = 'pin_changed'", rusqlite::params![listed[0] as i64, two_days]).unwrap();
        let row = ("sam changed the pin “Nightly build”".to_owned(), None, Some("sam".to_owned()), Some(KnownBy::OwnKey), true, true);
        // (b-1 pinned it.)
        let expected = (row, [1, 0, 1, 1], vec![("b-1".to_owned(), 1), ("sam".to_owned(), 1)]);
        assert_eq!((counted, stand()), (expected.clone(), expected));
    }

    /// What is made as a person archives a pin's row: their own change, written since their
    /// app listed the row or while the Archive waits, goes with it; what someone else changes
    /// stays news, with the person's own after it, also where it comes as the Archive writes
    /// what was counted. (Faults: their own change kept the row in Activity, which they had
    /// archived; one made as the Archive wrote was counted on the archived row, unseen by
    /// anyone till its minute was up; and their own after an agent's took that with it.)
    #[test]
    fn an_archive_takes_the_persons_own_changes_since_and_no_one_elses() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let kim = person("kim");
        let stands = ["own-since", "own-as-it-waits", "news-since", "news-as-it-writes"].map(|name| {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            let listed = changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
            mark_as(&eng, &kim, &listed, LOOK);
            // (Its minute passed, so the next change is written at once.)
            pin_aged(&eng, name, 1);
            let archive = || mark_as(&eng, &kim, &listed, ARCHIVE);
            match name {
                "own-since" => {
                    change_pin_as(&eng, &kim, name, 2);
                    archive();
                }
                "own-as-it-waits" => {
                    let (comes, go) = held_as_it_comes(&eng);
                    std::thread::scope(|s| {
                        s.spawn(archive);
                        comes.recv_timeout(HELD).expect("the Archive comes");
                        change_pin_as(&eng, &kim, name, 2);
                        go.send(()).unwrap();
                    });
                }
                "news-since" => {
                    change_pin(&eng, name, 2);
                    change_pin_as(&eng, &kim, name, 3);
                    write_minute(&eng, name);
                    archive();
                }
                _ => {
                    change_pin(&eng, name, 2);
                    let listed = changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs;
                    change_pin(&eng, name, 3);
                    let (takes, go) = held_as_taken(&eng);
                    std::thread::scope(|s| {
                        let made = s.spawn(|| mark_as(&eng, &kim, &listed, ARCHIVE));
                        until("the Archive writes what is counted, or is made", HELD.as_secs(), &|| takes.try_recv().is_ok() || made.is_finished());
                        change_pin(&eng, name, 4);
                        go.send(()).unwrap();
                    });
                }
            }
            let counted = changes_stand(&eng, &kim, name);
            eng.write_counted_pin_changes();
            (name, counted, changes_stand(&eng, &kim, name))
        });
        let last_kims = |name: &str| format!("The pin “{name}” was changed 2 times, last by kim");
        let expected = [
            ("own-since", vec![(true, true, false, last_kims("own-since"))]),
            ("own-as-it-waits", vec![(true, true, false, last_kims("own-as-it-waits"))]),
            ("news-since", vec![(false, false, false, last_kims("news-since"))]),
            ("news-as-it-writes", changed_once("news-as-it-writes")),
        ];
        assert_eq!(stands, expected.map(|(name, stand)| (name, stand.clone(), stand)));
    }

    /// Changes counted together are written, told and listed as theirs who made them, where a
    /// look came between: each by its own maker, never the last one's; and a person's own
    /// change reads nothing that others made before it and they haven't seen, written as
    /// counted. (Faults: with a look between, an agent's change was stored and told as
    /// another's, or as a person's. A person's own change, once written, read the agent's
    /// before it; and their own before an agent's was said to them as news with it, till it
    /// was written or, where no one looked between, for good.)
    #[test]
    fn changes_counted_together_stay_theirs_who_made_them() {
        let (eng, _dir) = test_engine();
        site(&eng);
        eng.pin_changes.writer.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lead, kim, sam) = (agent_caller(&eng, "site", "lead"), person("kim"), person("sam"));
        for name in ["build", "tests", "docs", "between", "own", "own-looked"] {
            pin(&eng, name);
            change_pin(&eng, name, 1);
            for who in [&kim, &sam] {
                mark_as(&eng, who, &changes_row(&eng, who, name, false).expect("the pin's changes").seqs, LOOK);
            }
        }
        let look = |name: &str| mark_as(&eng, &kim, &changes_row(&eng, &kim, name, false).expect("the pin's changes").seqs, LOOK);
        // (b-1's, a look of kim's, and then another agent's, or a person's.)
        for (name, then) in [("build", &lead), ("tests", &sam)] {
            change_pin(&eng, name, 2);
            look(name);
            change_pin_as(&eng, then, name, 3);
            change_pin_as(&eng, then, name, 4);
        }
        // (b-1's, written, and sam's own counted after it; and b-1's again after that.)
        for name in ["docs", "between"] {
            change_pin(&eng, name, 2);
            write_minute(&eng, name);
            change_pin_as(&eng, &sam, name, 3);
        }
        change_pin(&eng, "between", 4);
        // (Sam's own, and then b-1's: news to sam, alone, whether kim looked between or not.)
        for name in ["own", "own-looked"] {
            change_pin_as(&eng, &sam, name, 2);
            if name == "own-looked" {
                look(name);
            }
            change_pin(&eng, name, 3);
        }
        let stand = || {
            let of = |who: &CallerContext, name: &str| changes_stand(&eng, who, name).into_iter().map(|(_, seen, _, line)| (seen, line)).collect::<Vec<_>>();
            [of(&kim, "build"), of(&kim, "tests"), of(&sam, "tests"), of(&sam, "docs"), of(&sam, "between"), of(&sam, "own"), of(&sam, "own-looked"), of(&kim, "own")]
        };
        let line = |line: &str| vec![(false, line.to_owned())];
        let rows = [
            line("lead changed the pin “build” 2 times"),
            line("sam changed the pin “tests” 2 times"),
            line("The pin “tests” was changed 3 times, last by sam"),
            line("The pin “docs” was changed 2 times, last by sam"),
            line("The pin “between” was changed 3 times, last by b-1"),
            line("b-1 changed the pin “own”"),
            line("b-1 changed the pin “own-looked”"),
            line("The pin “own” was changed 2 times, last by b-1"),
        ];
        let counted = stand();
        let pushes = eng.subscribe_push();
        eng.write_counted_pin_changes();
        let written = stand();
        let mut told: Vec<(String, String, Option<String>)> = pushes
            .try_iter()
            .filter_map(|p| match p {
                ServerPush::Event(ev) if ev.kind == EventKind::PinChanged => Some((ev.summary, ev.handle.unwrap_or_default(), ev.payload["by_person"].as_str().map(str::to_owned))),
                _ => None,
            })
            .collect();
        told.sort();
        let of = |summary: &str, handle: &str, person: Option<&str>| (summary.to_owned(), handle.to_owned(), person.map(str::to_owned));
        let expected = [
            of("b-1 changed the pin “between”", "b-1", None),
            of("b-1 changed the pin “build”", "b-1", None),
            of("b-1 changed the pin “own-looked”", "b-1", None),
            of("b-1 changed the pin “own”", "b-1", None),
            of("b-1 changed the pin “tests”", "b-1", None),
            of("lead changed the pin “build” 2 times", "lead", None),
            of("sam changed the pin “between”", "", Some("sam")),
            of("sam changed the pin “docs”", "", Some("sam")),
            of("sam changed the pin “own-looked”", "", Some("sam")),
            of("sam changed the pin “own”", "", Some("sam")),
            of("sam changed the pin “tests” 2 times", "", Some("sam")),
        ];
        // (As they are listed before they are written and after, and as they are stored and told.)
        assert_eq!((counted, written, told), (rows.clone(), rows, expected.to_vec()));
    }

    /// A list asked for as a pin's counted changes are written has them, so a look at it
    /// reads nothing it didn't show. (Fault: taken and not yet in the database, they were in
    /// no list, and the look at that list read them with the change before.)
    #[test]
    fn a_list_asked_for_as_a_pins_counted_changes_are_written_has_them() {
        use crate::engine::tests::until;
        let (eng, _dir) = test_engine();
        site(&eng);
        pin(&eng, "build");
        change_pin(&eng, "build", 1);
        change_pin(&eng, "build", 2);
        let (takes, go) = held_as_taken(&eng);
        pin_aged(&eng, "build", 1);
        eng.ensure_pin_writer();
        takes.recv_timeout(HELD).expect("the writer takes them");
        let kim = person("kim");
        let shown = std::thread::scope(|s| {
            let looks = s.spawn(|| {
                let shown = changes_stand(&eng, &kim, "build");
                mark_as(&eng, &kim, &changes_row(&eng, &kim, "build", false).expect("the pin's changes").seqs, LOOK);
                shown
            });
            until("the list is read and looked at, or waits", HELD.as_secs(), &|| looks.is_finished() || eng.pin_changes.waiting() > 0);
            go.send(()).unwrap();
            looks.join().unwrap()
        });
        let twice = |seen: bool| vec![(false, seen, false, "b-1 changed the pin “build” 2 times".to_owned())];
        assert_eq!((shown, changes_stand(&eng, &kim, "build")), (twice(false), twice(true)));
    }

    /// What is still asked of the person is listed however far back it was asked: a
    /// decision under Decisions, a file still on the host, whatever came after it (6,000
    /// pin changes, and 5,000 items more than the list reaches).
    #[test]
    fn what_is_still_asked_is_listed_however_far_back() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let b1 = agent_caller(&eng, "site", "b-1");
        ask(&eng, &b1, Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: "Ship on Friday?".into(), owner: None }).unwrap();
        for name in ["build", "deploy", "tests"] {
            pin(&eng, name);
            pin_written(&eng, name, 2_000);
        }
        let kim = person("kim");
        let wants = |eng: &Arc<ArmadaEngine>| list(eng, &kim, &[ActivityKind::WantsYou], false).items.into_iter().map(|i| (i.line, i.state)).collect::<Vec<_>>();
        let decision = vec![("b-1 asks you to decide: Ship on Friday?".to_owned(), ActivityState::Open)];
        assert_eq!(wants(&eng), decision);
        let agent = eng.db.get_agent("site", "b-2").unwrap();
        for _ in 0..ACTIVITY_REACH + 1 {
            eng.db.append_event("site", Some(&agent.agent_id), Some("b-2"), EventKind::AgentExited, "b-2 exited with code 1", serde_json::json!({ "code": 1 }), None).unwrap();
        }
        assert_eq!(wants(&eng), decision);
        let took = std::time::Instant::now();
        let all = list(&eng, &kim, &[], false);
        let took = took.elapsed();
        let held = std::time::Instant::now();
        let reach = eng.db.activity_reach("site", "kim", ACTIVITY_REACH).unwrap().len();
        eprintln!("a full reach ({reach} items, 6,000 pin changes and 3 runs, a decision past it): the list in {took:?}, the reach's hold of the lock {:?}", held.elapsed());
        // (Every item reached, the three pins' rows and the decision: the page the newest.)
        assert_eq!((all.total as usize, all.items.len(), all.more), (ACTIVITY_REACH + 3 + 1, ACTIVITY_PAGE_MAX as usize, true));
        // (A mark of as many as a list reaches, its one transaction; more, refused in words.)
        let mut seqs: Vec<u64> = eng.db.activity_reach("site", "kim", ACTIVITY_REACH).unwrap().into_iter().map(|r| r.seq).collect();
        let took = std::time::Instant::now();
        ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: seqs.clone(), seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        eprintln!("a mark of {} items: {:?}", seqs.len(), took.elapsed());
        seqs.push(1);
        let refused =
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs, seen: Some(true), archived: None, counted_to: None, unread: None }).expect_err("more than a list reaches, marked");
        assert!(refused.contains("at most 5000 items are marked at once"), "{refused}");
    }

    /// A list costs what it lists, not what the tree has done: a tree of a million events
    /// of other kinds and 200 of Activity's is listed for what a tree of those 200 alone
    /// is, and so is the read that holds the database's one lock (the reach), and a search
    /// of its whole history and a step of it (what holds the lock while it searches). Counted in
    /// what SQLite does, its machine's steps, not in milliseconds: a busy computer stretched
    /// a sound list past the 200 ms it was given (207 ms to 1.18 s, cost-tests). (Before,
    /// every event of the tree was read under the lock: 0.9 s at 1.35 million.)
    #[test]
    fn a_list_costs_what_it_lists_not_what_the_tree_has_done() {
        let (eng, _dir) = test_engine();
        site(&eng);
        // (The same 200 alone, in a tree of their own.)
        project(&eng, "calm");
        let calm = eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: AgentManifest::minimal("calm", "b-2", CliKind::Command, "/srv/calm"), start_now: false } });
        assert!(calm.ok, "{:?}", calm.error);
        let calm = eng.db.get_agent("calm", "b-2").unwrap();
        let made = std::time::Instant::now();
        let agent = eng.db.get_agent("site", "b-2").unwrap();
        let kind = serde_json::to_string(&EventKind::PeerMessage).unwrap();
        // Keep 5,000 unlisted messages between each pair of files. SQLite
        // can insert each block in one statement.
        let messages = r#"WITH RECURSIVE batch(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM batch WHERE n < 5000)
            INSERT INTO events(ts, tree_id, agent_id, handle, kind, summary, payload_json)
            SELECT ?1, 'site', ?2, 'b-2', ?3, 'message to lead', '{"to":"lead"}' FROM batch"#;
        for block in 0..200 {
            assert_eq!(eng.db.with_conn(|c| c.execute(messages, rusqlite::params![now_ms(), agent.agent_id, kind]).unwrap()), 5_000);
            let item = format!("f-{block}");
            eng.db.append_event("site", Some(&agent.agent_id), Some("b-2"), EventKind::FileSent, "sent", serde_json::json!({ "item_id": item, "name": "out.log", "size": 10 }), None).unwrap();
            eng.db.append_event("calm", Some(&calm.agent_id), Some("b-2"), EventKind::FileSent, "sent", serde_json::json!({ "item_id": item, "name": "out.log", "size": 10 }), None).unwrap();
        }
        let made = made.elapsed();
        let step = steps_of(&eng);
        let dana = person("dana");
        // (A tree's list, then its reach: each one's steps and time.)
        let cost = |tree: &str| {
            let (from, at) = (step(), std::time::Instant::now());
            let page = match ask(
                &eng,
                &dana,
                Request::ActivityList { tree_id: tree.into(), kinds: Vec::new(), archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false },
            ) {
                Ok(ResponseData::Activity(page)) => page,
                other => panic!("{tree}: no page: {other:?}"),
            };
            let listed = (step() - from, at.elapsed());
            assert_eq!((page.total, page.items.len()), (200, 200), "{tree}");
            let (from, at) = (step(), std::time::Instant::now());
            let reach = eng.db.activity_reach(tree, "dana", ACTIVITY_REACH).unwrap();
            assert_eq!(reach.len(), 200, "{tree}");
            let reached = (step() - from, at.elapsed());
            let find = ActivityFind::parse("out.log who:b-2", now_ms(), |_| 0).unwrap();
            let (from, at) = (step(), std::time::Instant::now());
            let page = match ask(
                &eng,
                &dana,
                Request::ActivitySearch {
                    tree_id: tree.into(),
                    find: find.clone(),
                    kinds: Vec::new(),
                    archived: false,
                    before_seq: None,
                    limit: 0,
                    news_after: None,
                    sort: None,
                    skip: 0,
                    counts: false,
                    fresh: Vec::new(),
                },
            ) {
                Ok(ResponseData::Activity(page)) => page,
                other => panic!("{tree}: no search: {other:?}"),
            };
            assert_eq!(page.total, 200, "{tree}");
            let searched = (step() - from, at.elapsed());
            let (from, at) = (step(), std::time::Instant::now());
            let (rows, _) = eng.db.activity_find_step(tree, "dana", &find, &[], FindIn::Listed, false, u64::MAX, FIND_STEP).unwrap();
            assert_eq!(rows.len(), 200, "{tree}");
            (listed, reached, searched, (step() - from, at.elapsed()))
        };
        let (calm, site) = (cost("calm"), cost("site"));
        eprintln!(
            "1,000,000 events and 200 of Activity's (made in {made:?}): the list {} steps ({:?}), the reach under the lock {} ({:?}), a search {} ({:?}), its step under the lock {} ({:?}); the 200 alone: {} ({:?}), {} ({:?}), {} ({:?}), {} ({:?})",
            site.0.0, site.0.1, site.1.0, site.1.1, site.2.0, site.2.1, site.3.0, site.3.1, calm.0.0, calm.0.1, calm.1.0, calm.1.1, calm.2.0, calm.2.1, calm.3.0, calm.3.1
        );
        // (What each costs there, twice and a little over at most: a list that read the
        // tree's every event would be thousands of times what the 200 alone cost.)
        let within = |there: u64, alone: u64| there <= 2 * alone + 1_000;
        assert!(within(site.0.0, calm.0.0), "the list cost {} steps, the 200 alone {}", site.0.0, calm.0.0);
        assert!(within(site.1.0, calm.1.0), "the reach held the lock for {} steps, the 200 alone {}", site.1.0, calm.1.0);
        assert!(within(site.2.0, calm.2.0), "the search cost {} steps, the 200 alone {}", site.2.0, calm.2.0);
        assert!(within(site.3.0, calm.3.0), "a search's step held the lock for {} steps, the 200 alone {}", site.3.0, calm.3.0);
    }

    /// The steps SQLite's machine has taken so far on the daemon's one connection, asked by
    /// this thread: nothing another thread of the engine reads meanwhile.
    fn steps_of(eng: &ArmadaEngine) -> impl Fn() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        let steps = Arc::new(AtomicU64::new(0));
        let (counted, me) = (steps.clone(), std::thread::current().id());
        eng.db.with_conn(|c| {
            c.progress_handler(
                1,
                Some(move || {
                    if std::thread::current().id() == me {
                        counted.fetch_add(1, Ordering::Relaxed);
                    }
                    false
                }),
            )
            .unwrap()
        });
        move || steps.load(Ordering::Relaxed)
    }

    /// A mark reads each run of a pin's changes once, and no further than it goes: naming
    /// every change of one costs little more than naming its newest, and as many runs of one
    /// change cost no more than one run of them all. Counted in SQLite's own steps. (Fault: the
    /// whole run was read again for each change named, 25 million rows for 5,000 of one, with
    /// every other write waiting.)
    #[test]
    fn a_mark_reads_each_run_of_a_pins_changes_once() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let kim = person("kim");
        let run = |n: usize, name: &str| {
            let changes = eng.db.with_conn(|c| {
                let mut all = c.prepare("SELECT seq FROM events WHERE act_key = ?1 AND act = 'pin_changed' ORDER BY seq").unwrap();
                all.query_map([name], |r| r.get::<_, i64>(0)).unwrap().map(|s| s.unwrap() as u64).collect::<Vec<_>>()
            });
            assert_eq!(changes.len(), n, "{name}");
            changes
        };
        const N: usize = 1_000;
        pin(&eng, "build");
        pin_written(&eng, "build", N);
        pin(&eng, "deploy");
        let agent = eng.db.get_agent("site", "b-1").unwrap();
        for _ in 0..N {
            pin_written(&eng, "deploy", 1);
            eng.db.append_event("site", Some(&agent.agent_id), Some("b-1"), EventKind::PinAdded, "pinned", serde_json::json!({ "name": "deploy", "title": "deploy" }), None).unwrap();
        }
        let (one, apart) = (run(N, "build"), run(N, "deploy"));
        let step = steps_of(&eng);
        let cost = |seqs: &[u64]| {
            let from = step();
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: seqs.to_vec(), seen: Some(false), archived: None, unread: Some(true), counted_to: None }).unwrap();
            step() - from
        };
        // (Marked once first, for each to write over marks that are there.)
        cost(&one);
        cost(&apart);
        let (newest, all, each) = (cost(&one[N - 1..]), cost(&one), cost(&apart));
        eprintln!("{N} changes of one run marked by its newest in {newest} steps, by all of them in {all}; {N} runs of one in {each}");
        assert!(all <= 2 * newest, "named each, {N} changes of one run cost {all} steps, by the newest {newest}");
        assert!(each <= 2 * all, "{N} runs of one change cost {each} steps, one run of {N} {all}");
    }

    /// A person's marks go with their events, whatever removes them; a mark asked of
    /// another tree's event changes nothing of it.
    #[test]
    fn marks_go_with_their_events_and_stay_in_their_tree() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let seq = event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        let ana = person("ana");
        ask(&eng, &ana, Request::ActivityMark { tree_id: "site".into(), seqs: vec![seq], seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        // (Asked under another tree: nothing of it changed.)
        eng.db.mark_activity("other", "ana", &[seq], Some(false), Some(true), None).unwrap();
        let page = list(&eng, &ana, &[], false);
        assert_eq!((page.items.len(), page.items[0].seen, page.unseen), (1, true, 0));
        let marks = |eng: &Arc<ArmadaEngine>| eng.db.with_conn(|c| c.query_row("SELECT COUNT(*) FROM activity_marks", [], |r| r.get::<_, i64>(0)).unwrap());
        assert_eq!(marks(&eng), 1);
        eng.db.with_conn(|c| c.execute("DELETE FROM events WHERE seq = ?1", [seq as i64]).unwrap());
        assert_eq!(marks(&eng), 0);
    }

    /// A row the list counts is always said, so it can be seen and marked: two approvals as
    /// an older build wrote them (no `choices`, which today's type needs) and a job's end
    /// whose payload can't be read at all are each listed once, as their events put them,
    /// offering their agent alone. Where it stands is said where it can be told: the
    /// approval its agent no longer stands on is answered, the one it still stands on is "as
    /// it stood". Marked seen by a person, nothing is left unseen.
    #[test]
    fn what_an_older_build_wrote_is_said_and_can_be_marked_seen() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let older = |id: &str| serde_json::json!({ "kind": "waiting_approval", "approval_id": id, "summary": "Run make?", "raw_box": "", "raised_at": 1 });
        let answered = event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 needs approval: Run make?", older("a-old"));
        let standing = event(&eng, "b-2", EventKind::ApprovalNeeded, "b-2 needs approval: Run make?", older("a-now"));
        let stands = ApprovalBox {
            approval_id: "a-now".into(),
            tool: None,
            command: None,
            summary: "Run make?".into(),
            choices: Vec::new(),
            raw_box: String::new(),
            raised_at: 1,
            reraise_count: 0,
            screen_key: String::new(),
            words_from: String::new(),
            shown_whole: true,
            unread: false,
        };
        state(&eng, "b-2", AgentState::WaitingApproval(stands));
        let unread = event(&eng, "c-1", EventKind::JobFinished, "job `build` failed (exit 2)", serde_json::json!({ "job_id": "j-1", "status": "failed" }));
        eng.db.with_conn(|c| c.execute("UPDATE events SET payload_json = '{\"job_id\": \"j-1\", ' WHERE seq = ?1", [unread as i64]).unwrap());
        let ana = person("ana");
        let page = list(&eng, &ana, &[], false);
        let said: Vec<_> = page.items.iter().map(|i| (i.seq, i.kind, i.line.as_str(), i.state, i.target.clone())).collect();
        let agent = |h: &str| ActivityTarget::Agent { handle: h.into() };
        assert_eq!(
            said,
            vec![
                (unread, ActivityKind::Job, "job `build` failed (exit 2)", ActivityState::AsItStood, agent("c-1")),
                (standing, ActivityKind::WantsYou, "b-2 needs approval: Run make?", ActivityState::AsItStood, agent("b-2")),
                (answered, ActivityKind::WantsYou, "b-1 needs approval: Run make?", ActivityState::Answered, agent("b-1")),
            ]
        );
        assert_eq!((page.total, page.unseen), (3, 3));
        ask(&eng, &ana, Request::ActivityMark { tree_id: "site".into(), seqs: vec![answered, standing, unread], seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        let page = list(&eng, &ana, &[], false);
        assert_eq!((page.total, page.items.len(), page.unseen), (3, 3, 0));
    }

    /// An intermediate release has already indexed old exits. An old
    /// terminal and a worker that shared a name must keep distinct
    /// histories, even after the terminal record has gone.
    #[test]
    fn older_terminal_exits_keep_their_watch_text_and_leave_worker_failures_in_activity() {
        let (eng, dir) = test_engine();
        site(&eng);
        let mut term = AgentManifest::minimal("site", "shell", CliKind::Command, "/srv/site");
        term.role = Some(olo_armada_proto::TERMINAL_ROLE.into());
        let terminal = eng.db.upsert_agent_made(&term, true).unwrap();
        let exit = |id: Option<&str>, label: &str, payload| eng.db.append_event("site", id, Some("shell"), EventKind::AgentExited, label, payload, Some(label.to_owned())).unwrap().seq;
        let old = exit(Some(&terminal.agent_id), "terminal marker", serde_json::json!({"code":1}));
        let worker = exit(Some("worker-before-shell"), "worker marker", serde_json::json!({"code":2}));
        let plain = exit(None, "older marker", serde_json::json!({"code":3}));
        let explicit = exit(Some(&terminal.agent_id), "normal marker", serde_json::json!({"code":4,"terminal":false}));
        let modern = exit(Some(&terminal.agent_id), "modern marker", serde_json::json!({"code":5,"terminal":true}));
        let watch = |engine: &ArmadaEngine| engine.db.list_events_since("site", 0, &[EventKind::AgentExited], 20).unwrap();
        let saved = watch(&eng);
        eng.db.mark_activity("site", "ana", &[worker], Some(true), None, None).unwrap();
        eng.db.with_conn(|c| {
            c.execute_batch(
                "DROP TRIGGER activity_late;
                 ALTER TABLE events DROP COLUMN act_checked;
                 UPDATE agents SET pruned = 1 WHERE tree_id = 'site' AND handle = 'shell';",
            )
            .unwrap();
        });
        super::super::tests::ended(eng);
        for _ in 0..2 {
            let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
            let mut fill = crate::db::FillState::default();
            while eng.db.fill_activity_step(&mut fill, 2).unwrap() {}
            while eng.db.fill_activity_text_step(2).unwrap() {}
            assert_eq!(watch(&eng), saved);
            let ana = person("ana");
            let page = list(&eng, &ana, &[ActivityKind::Agent], false);
            assert_eq!((page.total, page.unseen), (3, 2));
            assert_eq!(page.items.iter().map(|item| item.seq).collect::<Vec<_>>(), [explicit, plain, worker]);
            assert!(search(&eng, &ana, "terminal marker", None).unwrap().items.is_empty());
            assert_eq!(search(&eng, &ana, "worker marker", None).unwrap().items[0].seq, worker);
            let detail = |seq| ask(&eng, &ana, Request::ActivityDetail { tree_id: "site".into(), seq });
            assert!(detail(old).is_err() && detail(modern).is_err());
            let Ok(ResponseData::ActivityDetail(body)) = detail(worker) else { panic!("the worker's failure disappeared") };
            assert_eq!(body.body, "worker marker");
            super::super::tests::ended(eng);
        }
    }

    /// A host from before Activity can still write files after an upgrade. The list
    /// and search need those files too, with each reader's marks on the original rows.
    #[test]
    fn activity_finds_files_written_by_an_older_host_after_the_upgrade() {
        let (eng, dir) = test_engine();
        site(&eng);
        let ana = person("ana");
        let first = event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-1", "name": "first.txt", "size": 3 }));
        ask(&eng, &ana, Request::ActivityMark { tree_id: "site".into(), seqs: vec![first], seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        let other = eng.db.append_event("other", None, None, EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-1", "name": "other.txt", "size": 3 }), None).unwrap();
        eng.db.mark_activity("other", "ana", &[other.seq], Some(true), Some(true), None).unwrap();
        let agent = eng.db.get_agent("site", "b-1").unwrap().agent_id;
        let start = || ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        let finish = |e: &Arc<ArmadaEngine>| {
            let mut state = crate::db::FillState::default();
            while e.db.fill_activity_step(&mut state, 2).unwrap() {}
            while e.db.fill_activity_text_step(2).unwrap() {}
        };
        let old_write = |e: &Arc<ArmadaEngine>, name: &str, ts: i64| {
            e.db.with_conn(|c| {
                let payload = serde_json::json!({ "item_id": name, "name": name, "size": 3 }).to_string();
                c.execute(
                    "INSERT INTO events(ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message)
                     VALUES(?1, 'site', ?2, 'b-1', '\"file_sent\"', 'sent', ?3, NULL)",
                    rusqlite::params![ts, agent, payload],
                )
                .unwrap();
                c.last_insert_rowid() as u64
            })
        };
        // Older marks had no separate flag for deliberately keeping an item unread.
        eng.db.with_conn(|c| c.execute_batch("DROP INDEX idx_activity_marks_kept; ALTER TABLE activity_marks DROP COLUMN unread;").unwrap());
        let at = now_ms() - 20_000;
        let middle = old_write(&eng, "mountain.txt", at);
        let last = event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-3", "name": "last.txt", "size": 3 }));
        super::super::tests::ended(eng);
        let again = start();
        finish(&again);
        let files = |e: &Arc<ArmadaEngine>, who: &CallerContext| list(e, who, &[ActivityKind::File], false).items.into_iter().map(|i| (i.seq, i.seen)).collect::<Vec<_>>();
        assert_eq!(files(&again, &ana), [(last, false), (middle, false), (first, true)]);
        assert_eq!(files(&again, &CallerContext::operator()), [(last, false), (middle, false), (first, false)]);
        let page = search(&again, &ana, "mountain", None).unwrap();
        assert_eq!(found(&page), [middle]);
        assert_eq!(page.items[0].at_ms, at);
        ask(&again, &ana, Request::ActivityMark { tree_id: "site".into(), seqs: vec![middle], seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        let late = old_write(&again, "valley.txt", at - 1);
        super::super::tests::ended(again);
        let next = start();
        finish(&next);
        assert_eq!(files(&next, &ana), [(late, false), (last, false), (middle, true), (first, true)]);
        assert_eq!(found(&search(&next, &ana, "valley", None).unwrap()), [late]);
        let elsewhere = next.db.activity_row("other", "ana", other.seq).unwrap().unwrap();
        assert!(elsewhere.seen && elsewhere.archived);
        super::super::tests::ended(next);
        let idle = start();
        assert_eq!(idle.db.activity_filling(), None);
        assert_eq!(files(&idle, &person("kim")), [(late, false), (last, false), (middle, false), (first, false)]);
        super::super::tests::ended(idle);
    }

    /// This database had Activity and search before a rollback. An intermediate
    /// host indexed past the missed change. A second rollback interrupts the
    /// repair and adds another file.
    #[test]
    fn an_interrupted_activity_upgrade_keeps_a_pin_run_and_finds_late_files() {
        let dir = super::super::tests::short_test_dir("old");
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let previous = rusqlite::Connection::open(dir.join("state/armada.db")).unwrap();
        previous
            .execute_batch(
                r#"
            CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, tree_id TEXT NOT NULL,
                agent_id TEXT, handle TEXT, kind TEXT NOT NULL, summary TEXT NOT NULL, payload_json TEXT NOT NULL, last_message TEXT,
                act TEXT, act_key TEXT, act_n INTEGER, act_from INTEGER, act_by TEXT, act_by_from INTEGER);
            INSERT INTO events VALUES
                (40,510,'site','one','b-1','"pin_changed"','changed','{"name":"build","count":1}',NULL,'pin_changed','build',1,NULL,'b-1',NULL),
                (41,520,'site','two','b-2','"pin_changed"','changed','{"name":"build","count":3}',NULL,NULL,NULL,NULL,NULL,NULL,NULL),
                (42,530,'site','one','b-1','"pin_changed"','changed','{"name":"build","count":1}',NULL,'pin_changed','build',2,40,'b-1',40),
                (43,540,'site','one','b-1','"file_sent"','sent','{"item_id":"old","name":"harbor.txt","size":4}',NULL,NULL,NULL,NULL,NULL,NULL,NULL);
            CREATE TABLE activity_marks(seq INTEGER NOT NULL, person TEXT NOT NULL, tree_id TEXT NOT NULL, seen_at INTEGER,
                archived INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (seq,person));
            INSERT INTO activity_marks VALUES(40,'ana','site',515,0);
            CREATE TABLE activity_text(seq INTEGER PRIMARY KEY, tree_id TEXT NOT NULL, who TEXT NOT NULL, who_key TEXT NOT NULL, words TEXT NOT NULL);
            CREATE TABLE daemon_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO daemon_meta VALUES('activity_text_checked','43');
        "#,
            )
            .unwrap();
        drop(previous);
        let (first, dir) = super::super::tests::test_engine_in(dir);
        site(&first);
        assert!(first.db.fill_activity_step(&mut crate::db::FillState::default(), 2).unwrap());
        first.db.with_conn(|c| {
            c.execute_batch(
                r#"
            INSERT INTO events(ts,tree_id,agent_id,handle,kind,summary,payload_json,last_message)
            VALUES(500,'site','two','b-2','"file_sent"','sent','{"item_id":"late","name":"harbor-late.txt","size":3}',NULL);
        "#,
            )
            .unwrap()
        });
        super::super::tests::ended(first);
        let again = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        assert_eq!(again.db.activity_filling(), Some((2, 5)));
        let mut state = crate::db::FillState::default();
        while again.db.fill_activity_step(&mut state, 2).unwrap() {}
        while again.db.fill_activity_text_step(2).unwrap() {}
        let run = again.db.pin_run("site", "ana", "build").unwrap().unwrap();
        assert_eq!((run.head.seq, run.from, run.total, run.unseen, run.unseen_from, run.by_from), (42, 40, 5, 4, Some(41), 42));
        assert_eq!(found(&search(&again, &person("ana"), "harbor", None).unwrap()), [44, 43]);
        let events = again.db.list_events_since("site", 40, &[EventKind::FileSent], 10).unwrap();
        assert_eq!(events.iter().map(|e| (e.seq, e.ts, e.agent_id.as_deref())).collect::<Vec<_>>(), [(43, 540, Some("one")), (44, 500, Some("two"))]);
        super::super::tests::ended(again);
    }

    /// A host's database from before Activity's columns lists its events as a new one does
    /// once this build has read its history, after it answers, a step at a time: a file, a
    /// stop on a failure, a terminal's end (none), a decision a person asked (theirs, seen
    /// by them), a pin's changes counted into their run (and not said to be one's where
    /// another's are among them). Till it is read whole nothing is listed, and how far is
    /// said; a daemon ended half way leaves it to the next start to go on from there, never
    /// from nothing and never taken for read; a change written meanwhile is counted into
    /// its run once it is.
    #[test]
    fn an_older_databases_history_is_read_on_from_where_it_stopped() {
        let (eng, dir) = test_engine();
        site(&eng);
        let mut term = AgentManifest::minimal("site", "shell", CliKind::Command, "/srv/site");
        term.role = Some(olo_armada_proto::TERMINAL_ROLE.into());
        term.parent_handle = Some("lead".into());
        assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: term, start_now: false } }).ok);
        event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-1", "name": "a.txt", "size": 3 }));
        event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        // (As an older daemon wrote a terminal's end: no word of it on the event.)
        let shell = event(&eng, "shell", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        ask(&eng, &person("ana"), Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: "Ship it?".into(), owner: None }).unwrap();
        pin(&eng, "build");
        pin_written(&eng, "build", 3);
        // (Ana's change and b-1's, written as one: by_others_too.)
        let mixed = serde_json::json!({ "name": "build", "title": "build", "count": 2, "first_ms": now_ms(), "by_person": "ana", "by_others_too": true });
        eng.db.append_event("site", None, None, EventKind::PinChanged, "two changes", mixed, None).unwrap();
        let said = |eng: &Arc<ArmadaEngine>, who: &str| list(eng, &person(who), &[], false).items.into_iter().map(|i| (i.line, i.seen, i.count)).collect::<Vec<_>>();
        let listed = vec![
            ("The pin “build” was changed 5 times, last by ana".to_owned(), false, 5),
            ("b-1 pinned “build”".to_owned(), false, 1),
            ("ana asks you to decide: Ship it?".to_owned(), true, 1),
            ("b-2 stopped: it exited with code 1".to_owned(), false, 1),
            ("b-1 sent a.txt (3\u{a0}bytes)".to_owned(), false, 1),
        ];
        // (Written live, the terminal's end that says nothing of a terminal is listed: the
        // reading knows it from the agent's record, and leaves it out.)
        let live: Vec<_> = said(&eng, "ana").into_iter().filter(|l| !l.0.starts_with("shell ")).collect();
        assert_eq!(live, listed);
        eng.db.with_conn(|c| {
            c.execute_batch(
                "UPDATE agents SET pruned = 1, lineage_json = json_remove(lineage_json, '$.opened_by_person') WHERE tree_id = 'site' AND handle = 'shell';
                 DROP INDEX idx_events_listed; DROP INDEX idx_events_act_key;
                 ALTER TABLE events DROP COLUMN act; ALTER TABLE events DROP COLUMN act_key; ALTER TABLE events DROP COLUMN act_n; ALTER TABLE events DROP COLUMN act_from;
                 ALTER TABLE events DROP COLUMN act_by; ALTER TABLE events DROP COLUMN act_by_from;
                 DELETE FROM activity_marks;",
            )
            .unwrap()
        });
        // (Each a start of this build on that database, as the daemon is: its reading begun
        // by the test, a step of 3 events at a time.)
        let start = || ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        let first = start();
        let (read, of) = first.db.activity_filling().expect("taken for read");
        assert_eq!(read, 0);
        let page = list(&first, &person("ana"), &[], false);
        assert_eq!((page.items.len(), page.reading), (0, Some(ActivityReading { read: 0, of })));
        let mut state = crate::db::FillState::default();
        // (3 events: ended there. Another program writing as the step begins: the step
        // waits for it. Begun DEFERRED, the step read and was then refused its write. Its
        // commit waits on no disk: at SQLite's own `synchronous = FULL`, on a computer writing
        // hard, it held the lock past the step's 5 s, and the step said `Busy`, as it should.)
        let other = rusqlite::Connection::open(dir.join("state/armada.db")).unwrap();
        other.execute_batch("PRAGMA synchronous = OFF; BEGIN IMMEDIATE; INSERT INTO daemon_meta(key, value) VALUES('another_program', 'wrote')").unwrap();
        let commit = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            other.execute_batch("COMMIT").unwrap();
        });
        let stepped = first.db.fill_activity_step(&mut state, 3);
        commit.join().unwrap();
        assert!(stepped.unwrap());
        assert_eq!(first.db.activity_filling(), Some((3, of)));
        // (Ended whole before the next opens on its database, and each after: an open or a
        // close of one file as another closes it stops the whole test program for good.)
        super::super::tests::ended(first);
        let again = start();
        assert_eq!(again.db.activity_filling(), Some((3, of)), "begun again from nothing, or taken for read");
        assert_eq!(list(&again, &person("ana"), &[], false).reading, Some(ActivityReading { read: 3, of }));
        // (b-1's change, written before the pin's others are read: counted into their run
        // once they are.)
        pin_written(&again, "build", 1);
        let mut state = crate::db::FillState::default();
        while again.db.fill_activity_step(&mut state, 3).unwrap() {}
        assert_eq!(again.db.activity_filling(), None);
        let now = said(&again, "ana");
        assert_eq!(now[0], ("The pin “build” was changed 6 times, last by b-1".to_owned(), false, 6));
        assert_eq!(now[1..], listed[1..]);
        let last = start();
        assert_eq!(last.db.activity_filling(), None);
        assert!(ask(&last, &person("ana"), Request::ActivityDetail { tree_id: "site".into(), seq: shell }).is_err());
        for eng in [last, again, eng] {
            super::super::tests::ended(eng);
        }
    }

    #[test]
    fn account_activity_gives_the_project_the_step_without_the_operator_details() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let waiting = event(&eng, "b-1", EventKind::StateChanged, "Waiting for quota.", serde_json::json!({
            "program":"codex", "account_change":"private-id", "transcript":"private-path",
            "account_step":{"step":"waiting_for_quota", "wake":24000, "expected":20000}
        }));
        let changed = eng.emit("site", None, None, EventKind::DaemonNotice, "Account changed.".into(), serde_json::json!({
            "account_operation":"private-operation", "label":"private-label", "program":"claude",
            "account_step":{"step":"changed"}
        }), None).unwrap().seq;
        let page = list(&eng, &person_now("sam"), &[ActivityKind::Agent], false);
        let row = |seq| page.items.iter().find(|i| i.seq == seq).unwrap();
        assert_eq!(row(waiting).target, ActivityTarget::Agent { handle: "b-1".into() });
        assert!(!serde_json::to_string(&page).unwrap().contains("private-"));
        assert_eq!(serde_json::to_value(&row(waiting).wording).unwrap(), serde_json::json!({
            "kind":"account","program":"codex","step":{"step":"waiting_for_quota","wake":24000,"expected":20000}
        }));
        assert_eq!(serde_json::to_value(&row(changed).wording).unwrap(), serde_json::json!({
            "kind":"account","program":"claude","step":{"step":"changed"}
        }));
    }

    /// A person on an app that knows Activity's People (wire level 3), as a bridge from
    /// elsewhere stamps them.
    fn person_now(handle: &str) -> CallerContext {
        CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..person(handle) }
    }

    /// A person on an app of this computer, by the handle it gives.
    fn local(handle: &str) -> CallerContext {
        let user = UserIdentity { handle: handle.into(), email: String::new(), display_name: handle.into(), auth_level: AuthLevel::LocalPeer { uid: 1000 } };
        CallerContext { user: Some(user), wire: Some(olo_armada_proto::WIRE_LEVEL), ..CallerContext::operator() }
    }

    fn send(eng: &Arc<ArmadaEngine>, caller: &CallerContext, to: &str, text: &str, envelope: MessageEnvelope) {
        let selector = TargetSelector { tree_id: "site".into(), handles: vec![to.into()], ..Default::default() };
        ask(eng, caller, Request::Send { selector, text: text.into(), envelope, pin: false, place: None, about: None, files: Vec::new(), reply_to: None }).unwrap();
    }

    /// What a person did is an item of People, theirs whichever agent it was done to, with
    /// how the host knew them: listed for everyone of the tree, seen by the one who did it,
    /// never counted as new nor told as news, and sent to no app that doesn't know People
    /// (it would list each as one it can't say). An agent's own request is the agent's,
    /// whatever person its envelope names. Who answered what was asked is said with it; a
    /// Status Board card says a person changed it.
    #[test]
    fn what_people_do_is_listed_for_everyone_and_counted_for_no_one() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let (sam, ana) = (person_now("sam"), person_now("ana"));
        let asked = AgentState::WaitingQuestion(QuestionBox { question_id: "q-1".into(), prompt: "Which region?".into(), options: Vec::new(), queued: false, raised_at: now_ms(), dialog: None });
        state(&eng, "c-1", asked.clone());
        event(&eng, "c-1", EventKind::QuestionNeeded, "c-1 asks: Which region?", serde_json::to_value(&asked).unwrap());
        let b1 = agent_caller(&eng, "site", "b-1");
        let Ok(ResponseData::Board(board)) = ask(&eng, &b1, Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: "Ship on Friday?".into(), owner: None }) else { panic!("no board") };
        let decision = board.iter().find(|e| e.text == "Ship on Friday?").unwrap().id.clone();
        let news_from = list(&eng, &ana, &[], false).newest;

        let claims_sam = MessageEnvelope::Human { user: UserIdentity { handle: "sam".into(), email: String::new(), display_name: "sam".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } }, place: None };
        send(&eng, &sam, "b-1", "Rebase on main first.", claims_sam.clone());
        ask(&eng, &sam, Request::AgentStop { tree_id: "site".into(), handle: "b-2".into(), tree_subtree: false }).unwrap();
        // (The lead's, a harness's: a command shows no box to answer, and is refused it.)
        let assist = Request::AgentSetAssist { tree_id: "site".into(), handle: "lead".into(), auto_approve: Some(true), keep_going: None, full_permissions: None, keep_going_message: None, account_mcp: None };
        ask(&eng, &sam, assist).unwrap();
        ask(&eng, &sam, Request::ReminderAdd { agent_id: None, tree_id: "site".into(), handle: "b-1".into(), text: "Run the tests before you commit.".into(), give_now: false, place: None }).unwrap();
        ask(&eng, &sam, Request::AnswerQuestion { tree_id: "site".into(), handle: "c-1".into(), question_id: "q-1".into(), answer: "eu-west".into() }).unwrap();
        ask(&eng, &sam, Request::BoardMove { tree_id: "site".into(), entry_id: decision.clone(), section: BoardSection::Next, owner: None }).unwrap();
        // (b-1's own message, its envelope naming sam: b-1's, never sam's.)
        send(&eng, &b1, "c-1", "Done with billing.", claims_sam);

        let page = list(&eng, &ana, &[], false);
        let people: Vec<(String, Option<String>, Option<KnownBy>, bool)> =
            page.items.iter().filter(|i| i.kind == ActivityKind::People).map(|i| (i.line.clone(), i.person.clone(), i.known_by, i.seen)).collect();
        let sams = |line: &str| (line.to_owned(), Some("sam".to_owned()), Some(KnownBy::OwnKey), false);
        assert_eq!(
            people,
            vec![
                sams("sam put “Ship on Friday?” under Next on the Status Board"),
                sams("sam answered c-1’s question"),
                sams("sam added a reminder for b-1: Run the tests before you commit."),
                sams("sam turned Auto Approve on for lead"),
                sams("sam stopped b-2"),
                sams("sam wrote to b-1: Rebase on main first."),
            ],
        );
        assert!(page.items.iter().all(|i| !i.line.contains("Done with billing")), "an agent's message was listed as a person's: {:?}", page.items);
        let agents_own = eng.db.list_events_since("site", 0, &[EventKind::PeerMessage], 100).unwrap().into_iter().find(|e| e.summary.contains("Done with billing")).unwrap();
        assert!(agents_own.payload.get("by_person").is_none() && matches!(serde_json::from_value(agents_own.payload["envelope"].clone()), Ok(MessageEnvelope::Peer { .. })), "{:?}", agents_own.payload);
        // (Who answered is said with what was asked.)
        let answered = |page: &ActivityPage| {
            page.items.iter().filter(|i| i.kind == ActivityKind::WantsYou).map(|i| (i.line.clone(), i.state, i.answered_by.as_ref().map(|a| (a.name.clone(), a.known_by)))).collect::<Vec<_>>()
        };
        let by_sam = Some(("sam".to_owned(), Some(KnownBy::OwnKey)));
        assert_eq!(
            answered(&page),
            vec![
                ("b-1 asks you to decide: Ship on Friday?".to_owned(), ActivityState::Answered, by_sam.clone()),
                ("c-1 asks: Which region?".to_owned(), ActivityState::Answered, by_sam),
            ],
        );
        // (Not counted, nor news: ana has only what was asked of her, both answered and new.)
        assert_eq!(page.unseen, 2);
        let Ok(ResponseData::Activity(news)) = ask(
            &eng,
            &ana,
            Request::ActivityList { tree_id: "site".into(), kinds: Vec::new(), archived: false, before_seq: None, limit: 0, news_after: Some(news_from), sort: None, skip: 0, counts: false },
        ) else {
            panic!("no page")
        };
        assert!(news.news.iter().all(|i| i.kind != ActivityKind::People), "{:?}", news.news);
        // (Sam's own are no news to sam: seen.)
        let theirs = list(&eng, &sam, &[ActivityKind::People], false);
        assert_eq!((theirs.items.len(), theirs.items.iter().all(|i| i.seen)), (6, true));
        // (An app that doesn't know People is sent none, and counts what it is sent.)
        let older = list(&eng, &person("ana"), &[], false);
        assert!(older.items.iter().all(|i| i.kind != ActivityKind::People));
        assert_eq!((older.total, older.unseen), (2, 2));
        // (An agent is told who, never how the host knew them.)
        let to_lead = list(&eng, &CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", "lead") }, &[], false);
        assert!(to_lead.items.iter().any(|i| i.kind == ActivityKind::People && i.person.as_deref() == Some("sam")));
        assert!(to_lead.items.iter().all(|i| i.wording.is_none()));
        assert!(to_lead.items.iter().all(|i| i.known_by.is_none() && i.answered_by.as_ref().is_none_or(|a| a.known_by.is_none())), "{:?}", to_lead.items);
        // (Nor in the events it reads, where a person reads it.)
        let watch = Request::Watch { tree_id: "site".into(), since: None, role_cursor: None, kinds: Vec::new(), timeout_secs: 0, limit: 500, ack_seq: None, auto_ack: false, handles: Vec::new(), full: false };
        let read = |caller: &CallerContext| match ask(&eng, caller, watch.clone()) {
            Ok(ResponseData::Events { events, .. }) => events.into_iter().filter(|e| e.payload.get("by_known").is_some()).map(|e| e.summary).collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        assert!(!read(&CallerContext::operator()).is_empty(), "no event of a person's, with how the host knew them");
        assert_eq!(read(&agent_caller(&eng, "site", "lead")), Vec::<String>::new(), "an agent was told how the host knew a person");
        // (The board's card: whose, and a person's.)
        let Ok(ResponseData::Board(board)) = ask(&eng, &ana, Request::BoardGet { tree_id: "site".into() }) else { panic!("no board") };
        let card = board.iter().find(|e| e.id == decision).unwrap();
        assert_eq!((card.updated_by.as_str(), card.updated_by_person, card.updated_by_known), ("sam", Some(true), Some(KnownBy::OwnKey)));
        ask(&eng, &b1, Request::BoardMove { tree_id: "site".into(), entry_id: decision.clone(), section: BoardSection::Doing, owner: None }).unwrap();
        let Ok(ResponseData::Board(board)) = ask(&eng, &ana, Request::BoardGet { tree_id: "site".into() }) else { panic!("no board") };
        let card = board.iter().find(|e| e.id == decision).unwrap();
        assert_eq!((card.updated_by.as_str(), card.updated_by_person, card.updated_by_known), ("b-1", Some(false), None));
        // (A person's Dismiss is theirs too, said as what it did, and leads nowhere: the
        // item is gone.)
        ask(&eng, &sam, Request::BoardRemove { tree_id: "site".into(), entry_id: decision }).unwrap();
        let page = list(&eng, &ana, &[ActivityKind::People], false);
        let took = page.items.iter().find(|i| i.line.contains("off the Status Board")).map(|i| (i.line.as_str(), i.person.as_deref(), &i.target));
        assert_eq!(took, Some(("sam took “Ship on Friday?” off the Status Board, from Doing", Some("sam"), &ActivityTarget::Unknown)), "{:?}", page.items);
    }

    /// The row tells what the reminder said then. The current reminder,
    /// a full message and an agent's settings have no place in its wording.
    #[test]
    fn activity_keeps_the_reminder_excerpt_and_model_shown_at_the_time() {
        use ActivityWording as W;
        let (eng, _dir) = test_engine();
        site(&eng);
        let sam = person_now("sam");
        let ana = person_now("ana");
        let add = Request::ReminderAdd { agent_id: None, tree_id: "site".into(), handle: "b-1".into(), text: format!("{}keep private", "a".repeat(120)), give_now: false, place: None };
        let Ok(ResponseData::Reminder { item, .. }) = ask(&eng, &sam, add) else { panic!("no reminder") };
        ask(&eng, &sam, Request::ReminderEdit { tree_id: "site".into(), handle: "b-1".into(), item_id: item.id, text: "kim started\nstudio".into() }).unwrap();
        // A host from before wording stored the two model choices but only
        // a reminder id. It may no longer have the reminder itself.
        let old = |line, payload| event(&eng, "b-1", EventKind::PersonActed, line, payload);
        let reminder = old("sam removed a reminder of b-1’s: Tuesday", serde_json::json!({"by_person":"sam", "did":"reminder_remove", "item_id":"old"}));
        let changed = old(
            "sam changed b-1 from Claude Code (claude-sonnet-5-5) to Pi (CLI default)",
            serde_json::json!({
                "by_person": "sam", "did": "changed_harness_or_model", "from": {"cli":"claude","model":"unused"},
                "reported_model": "claude-sonnet-5-5", "to":{"cli":"pi","model":null}, "removed":{"env":["private"]}
            }),
        );
        let page = list(&eng, &ana, &[ActivityKind::People], false);
        let wire = serde_json::to_string(&page).unwrap();
        assert!(!wire.contains("private") && !wire.contains("unused"));
        let page: ActivityPage = serde_json::from_str(&wire).unwrap();
        let find = |seq| page.items.iter().find(|i| i.seq == seq).unwrap();
        assert!(find(reminder).wording.is_none());
        assert_eq!(find(reminder).line, "sam removed a reminder of b-1’s: Tuesday");
        assert_eq!(
            find(changed).wording.as_deref(),
            Some(&W::ChangedHarness { handle: "b-1".into(), from: "Claude Code".into(), from_model: Some("claude-sonnet-5-5".into()), entry: false, to: "Pi".into(), to_model: None })
        );
        let excerpts: Vec<_> = page
            .items
            .iter()
            .filter_map(|i| match i.wording.as_deref()? {
                W::EditedReminder { text, .. } | W::AddedReminder { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(excerpts, ["kim started studio".to_owned(), format!("{}…", "a".repeat(119))]);
    }

    /// The reader in v2026.12.12.3 predates wording altogether. Read a real
    /// page with its two wire types, then send it back as that daemon would.
    #[test]
    fn a_release_without_wording_and_a_current_app_can_read_each_others_pages() {
        fn one() -> u32 {
            1
        }
        #[derive(serde::Serialize, serde::Deserialize)]
        struct OldItem {
            seq: u64,
            seqs: Vec<u64>,
            at_ms: i64,
            since_ms: i64,
            kind: ActivityKind,
            #[serde(default)]
            by: Option<String>,
            #[serde(default)]
            person: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            known_by: Option<KnownBy>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            answered_by: Option<PersonNamed>,
            line: String,
            target: ActivityTarget,
            #[serde(default)]
            state: ActivityState,
            #[serde(default = "one")]
            count: u32,
            #[serde(default)]
            seen: bool,
            #[serde(default)]
            archived: bool,
            #[serde(default)]
            file: Option<Delivery>,
        }
        #[derive(serde::Serialize, serde::Deserialize)]
        struct OldPage {
            items: Vec<OldItem>,
            unseen: u32,
            unseen_here: u32,
            total: u32,
            more: bool,
            #[serde(default)]
            marked: bool,
            #[serde(default)]
            news: Vec<OldItem>,
            #[serde(default)]
            newest: u64,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            reading: Option<ActivityReading>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            pins_new: Vec<olo_armada_proto::activity::PinNew>,
        }

        let (eng, _dir) = test_engine();
        site(&eng);
        pin(&eng, "draft");
        let mut lead = eng.db.get_agent("site", "lead").unwrap();
        (lead.state, lead.wait_state) = (AgentState::Idle, WaitState::WaitingForLead);
        lead.last_message = Some(format!("{}private tail", "a".repeat(160)));
        eng.db.save_agent(&mut lead).unwrap();
        event(&eng, "lead", EventKind::AgentIdle, "idle", serde_json::to_value(AgentState::Idle).unwrap());
        for writer in ["b-1", "b-2"] {
            event(&eng, writer, EventKind::PinChanged, "changed", serde_json::json!({"name":"draft", "title":"Draft", "count":1}));
        }
        event(
            &eng,
            "b-1",
            EventKind::PinSourceSet,
            "source",
            serde_json::json!({
                "name":"report", "title":"Report", "command":["make", "x".repeat(180), "private tail"], "every_secs":60, "cwd":"/srv/site"
            }),
        );
        // Read real start and refusal notices, and the public part of a
        // made-up signature. No key or service is involved.
        let items = ["check", "test", "report", "format", "review", "private tail"].map(|name| serde_json::json!({"kind":"hook","name":name,"file":"private tail","detail":"private tail"}));
        let mut brings: olo_armada_proto::FolderBrings = serde_json::from_value(serde_json::json!({"hash":"private tail","items":items})).unwrap();
        brings.items.push(serde_json::from_value(serde_json::json!({"kind":"mcp_named","held_off":true,"file":"x","name":"private tail"})).unwrap());
        brings.items.push(serde_json::from_value(serde_json::json!({"kind":"plugin","whose":"account","file":"x","name":"private tail"})).unwrap());
        eng.tell_brings(&lead, &brings, "", &eng.home_dir);
        eng.vault_share_refused("site", "b-2", "v1");
        event(
            &eng,
            "b-1",
            EventKind::DaemonNotice,
            "b-1 signed sam/site v2 with the crx key (v2).",
            serde_json::json!({
                "vault_signature":"sig","actor":"b-1","item_id":"v2","role":"crx","repo":"sam/site","tag":"v2","grant":"private tail","sha256":"private tail"
            }),
        );
        event(&eng, "b-2", EventKind::DaemonNotice, "Armada kept the model at Codex’s rate-limit menu.", serde_json::json!({"codex_rate_limit_menu":"kept_model"}));
        eng.emit(
            "site",
            None,
            None,
            EventKind::DaemonNotice,
            "Updated host to v2: Agent Screens v1 → v2, Skills".into(),
            serde_json::json!({
                "host_update":"updated","target":"v2","pieces":["Agent Screens v1 → v2","Skills"],"screens_updated":true,"screens_from":"v1"
            }),
            None,
        )
        .unwrap();
        let mut page = list(&eng, &person_now("sam"), &[], false);
        let wire = serde_json::to_string(&page).unwrap();
        assert!(!wire.contains("private tail"));
        use ActivityWording as W;
        let words: Vec<_> = page.items.iter().filter_map(|item| item.wording.as_deref()).collect();
        assert!(words.iter().any(|w| matches!(w, W::PinSourceSet { .. })));
        assert!(words.iter().any(|w| matches!(w, W::PinChanged { last, multiple: true, .. } if last == "b-2")));
        assert!(words.iter().any(|w| matches!(w, W::Waiting { excerpt: Some(_) })));
        assert!(words.iter().any(|w| matches!(w, W::ShareRefused { item, caller } if item == "v1" && caller == "b-2")));
        assert!(words.iter().any(|w| matches!(w, W::Signed { repo, .. } if repo == "sam/site")));
        assert!(words.iter().any(|w| matches!(w, W::CodexMenu { outcome } if outcome == "kept_model")));
        assert!(words.iter().any(|w| matches!(w, W::HostUpdated { from: Some(v), screens: true, skills: true, .. } if v == "v1")));
        assert!(words.iter().any(|w| matches!(w, W::Settings { clauses, .. } if clauses.len() == 2 && clauses[0].count == 6 && clauses[0].names.len() == 5)));
        // Readers at 7b825f9c3 know the field and ignore unfamiliar kinds.
        assert_eq!(words.len(), page.items.len());
        #[derive(serde::Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum EarlierWording {
            Started { handle: String },
            #[serde(other)]
            Unknown,
        }
        for item in &page.items {
            let words: EarlierWording = serde_json::from_value(serde_json::to_value(&item.wording).unwrap()).unwrap();
            if let EarlierWording::Started { handle } = words {
                panic!("older reader mistook the event for a start of {handle}");
            }
        }
        let old: OldPage = serde_json::from_str(&wire).unwrap();
        assert!(old.items.iter().any(|i| i.line == "The pin “Draft” was changed 2 times, last by b-2"));
        let read: ActivityPage = serde_json::from_value(serde_json::to_value(old).unwrap()).unwrap();
        // (An older one says neither its words by parts nor what the tab's count leaves out.)
        for item in &mut page.items {
            (item.wording, item.counted_to, item.uncounted) = (None, None, false);
        }
        assert_eq!(read, page);
    }

    /// What a person does to a project itself is an item of People in it, as what they do to
    /// its agents is: made (from a name, or a manifest), renamed, given another folder, given
    /// or cleared an accent colour, given another lead; going nowhere when pressed. A change
    /// that leaves it as it was is none, and the daemon's own settle of the old tree of
    /// terminals, which names that tree, is no one's.
    #[test]
    fn what_people_do_to_a_project_is_listed_in_it() {
        let (eng, dir) = test_engine();
        let (sam, ana) = (person_now("sam"), person_now("ana"));
        let folder = |path: &std::path::Path| {
            std::fs::create_dir_all(path).unwrap();
            std::fs::canonicalize(path).unwrap().to_string_lossy().into_owned()
        };
        let (shop, web) = (folder(&dir.join("shop")), folder(&eng.home_dir.join("web")));
        let Ok(ResponseData::Project { tree_id, .. }) = ask(&eng, &sam, Request::ProjectCreate { name: "Shop".into(), root_cwd: shop.clone(), make_folder: false, accent: None }) else { panic!("not made") };
        let edit = |by: &CallerContext, name: Option<&str>, folder: Option<&str>, accent: Option<&str>| {
            ask(&eng, by, Request::ProjectEdit { tree_id: tree_id.clone(), name: name.map(Into::into), root_cwd: folder.map(Into::into), make_folder: false, accent: accent.map(Into::into) }).unwrap();
        };
        edit(&sam, Some("Storefront"), None, None);
        edit(&ana, Some("Storefront"), Some(&shop), None);
        edit(&ana, None, Some(&web), None);
        edit(&sam, None, None, Some("Teal"));
        edit(&ana, None, None, Some("teal"));
        edit(&ana, None, None, Some("none"));
        for (handle, parent) in [("lead", None), ("b-1", Some("lead"))] {
            let mut m = AgentManifest::minimal(&tree_id, handle, CliKind::Claude, &web);
            m.parent_handle = parent.map(Into::into);
            m.role = parent.is_none().then(|| "lead".into());
            ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest: m, start_now: false }).unwrap();
        }
        ask(&eng, &sam, Request::TreeAdopt { tree_id: tree_id.clone(), new_owner_handle: "b-1".into(), from_fork: false }).unwrap();
        let docs = serde_json::from_value(serde_json::json!({ "tree_id": "docs", "name": "Docs", "root_cwd": web })).unwrap();
        ask(&eng, &ana, Request::TreeCreate { manifest: docs }).unwrap();
        // (The tree an app from before made for terminals, holding one, named "Terminals" by
        // the daemon as it starts.)
        eng.db.upsert_tree(&serde_json::from_value(serde_json::json!({ "tree_id": OLD_TERMINALS, "name": OLD_TERMINALS, "root_cwd": "/var/tmp" })).unwrap()).unwrap();
        let mut term = AgentManifest::minimal(OLD_TERMINALS, "term-1", CliKind::Command, "/var/tmp");
        term.role = Some(olo_armada_proto::TERMINAL_ROLE.into());
        eng.db.upsert_agent(&term).unwrap();
        eng.settle_old_terminals(true);
        assert_eq!(eng.db.get_tree(OLD_TERMINALS).unwrap().name, "Terminals");

        let people = |tree: &str| match ask(
            &eng,
            &ana,
            Request::ActivityList { tree_id: tree.into(), kinds: vec![ActivityKind::People], archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false },
        ) {
            Ok(ResponseData::Activity(page)) => page.items.into_iter().map(|i| (i.line, i.person, i.known_by, i.target)).collect::<Vec<_>>(),
            other => panic!("no page: {other:?}"),
        };
        let did = |who: &str, line: String, target| (format!("{who} {line}"), Some(who.to_owned()), Some(KnownBy::OwnKey), target);
        assert_eq!(
            people(&tree_id),
            vec![
                did("sam", "made b-1 the project’s lead".into(), ActivityTarget::Agent { handle: "b-1".into() }),
                did("ana", "removed the accent color of the project “Storefront”".into(), ActivityTarget::Unknown),
                did("sam", "changed the accent color of the project “Storefront” to teal".into(), ActivityTarget::Unknown),
                did("ana", "changed the folder of the project “Storefront” to ~/web".into(), ActivityTarget::Unknown),
                did("sam", "renamed the project “Shop” to “Storefront”".into(), ActivityTarget::Unknown),
                did("sam", format!("made the project “Shop”, in {shop}"), ActivityTarget::Unknown),
            ],
        );
        // (A colour's items carry the project's name and the colour's name in the list, so the
        // app can put them in its reader's language once it shows accent colours. Until then
        // it shows the host's English line.)
        let Ok(ResponseData::Activity(page)) = ask(
            &eng,
            &ana,
            Request::ActivityList { tree_id: tree_id.clone(), kinds: vec![ActivityKind::People], archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false },
        ) else {
            panic!("no page")
        };
        use olo_armada_proto::activity::ActivityWording as W;
        let colours: Vec<W> = page.items.iter().filter_map(|i| i.wording.as_deref()).filter(|w| matches!(w, W::ChangedAccent { .. } | W::RemovedAccent { .. })).cloned().collect();
        assert_eq!(colours, [W::RemovedAccent { name: "Storefront".into() }, W::ChangedAccent { name: "Storefront".into(), accent: "teal".into() }]);
        assert_eq!(people("docs"), vec![did("ana", "made the project “Docs”, in ~/web".into(), ActivityTarget::Unknown)]);
        assert_eq!(people(OLD_TERMINALS), Vec::new(), "the daemon's own settle was said as a person's");
    }

    #[test]
    fn only_the_current_conversation_report_is_open_when_two_share_a_millisecond() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let report = |id: &str| {
            eng.db
                .update_agent("site", "b-1", |agent| {
                    agent.lineage.unsure = Some(olo_armada_proto::ConversationUnsure { reported: Some(id.into()), at_ms: 42, why: "unverified startup".into(), passed_over: false });
                })
                .unwrap();
            event(&eng, "b-1", EventKind::DaemonNotice, "choose a conversation", serde_json::json!({ "conversation_to_choose": true, "reported": id, "at_ms": 42 }))
        };
        let first = report("fork-b");
        let latest = report("fork-c");
        // Activity lists only the latest request. A copied reference
        // can still take someone to an earlier one.
        let shown = ask(&eng, &person_now("ana"), Request::ActivityShow { tree_id: "site".into(), seqs: vec![first, latest] });
        let Ok(ResponseData::ActivityShown(page)) = shown else { panic!("{shown:?}") };
        let state = |seq| page.items.iter().find(|row| row.item.seq == seq).map(|row| row.item.state);
        assert_eq!((state(first), state(latest)), (Some(ActivityState::Answered), Some(ActivityState::Open)), "{page:?}");
    }

    /// A person's choice of an agent's conversation is theirs, an item of People that leads
    /// to its Conversation, and it answers what asked it of them only when it came after it:
    /// the daemon asks of an agent's conversation again and again, under one key.
    #[test]
    fn a_conversation_chosen_answers_only_what_was_asked_before_it() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let (sam, ana) = (person_now("sam"), person_now("ana"));
        let choose = |who: &CallerContext| ask(&eng, who, Request::SessionUse { tree_id: "site".into(), handle: "b-1".into(), conversation_id: None, conversation_cli: None }).unwrap();
        let asked = |page: &ActivityPage| page.items.iter().filter(|i| i.kind == ActivityKind::WantsYou).map(|i| (i.state, i.answered_by.as_ref().map(|a| a.name.clone()))).collect::<Vec<_>>();
        choose(&sam);
        // (Asked after sam chose, and answered since by no one: not sam's answer.)
        event(&eng, "b-1", EventKind::DaemonNotice, "b-1's conversation may have changed", serde_json::json!({ "conversation_to_choose": true, "at_ms": 1 }));
        assert_eq!(asked(&list(&eng, &ana, &[], false)), [(ActivityState::Answered, None)]);
        choose(&ana);
        let page = list(&eng, &sam, &[], false);
        assert_eq!(asked(&page), [(ActivityState::Answered, Some("ana".to_owned()))]);
        let to = ActivityTarget::Conversation { handle: "b-1".into() };
        let people: Vec<(&str, &ActivityTarget)> = page.items.iter().filter(|i| i.kind == ActivityKind::People).map(|i| (i.line.as_str(), &i.target)).collect();
        assert_eq!(people, [("ana chose a new conversation for b-1", &to), ("sam chose a new conversation for b-1", &to)]);
    }

    /// An app of this computer is the person its handle names: what they do is said to be
    /// theirs, known by this computer (never by a key), and the first time that handle is
    /// used, the account's marks are carried over to it, once; a handle with marks of its
    /// own (the same person through SSH) keeps its own. `oa` with no handle is the account.
    #[test]
    fn an_app_of_this_computer_is_its_handles_person_with_the_accounts_marks_once() {
        let (eng, dir) = test_engine();
        site(&eng);
        let first = event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        let second = event(&eng, "c-1", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        let account = CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..CallerContext::operator() };
        ask(&eng, &account, Request::ActivityMark { tree_id: "site".into(), seqs: vec![first], seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        // (Sam came through SSH by their own key first, and saw the second.)
        ask(&eng, &person_now("sam"), Request::ActivityMark { tree_id: "site".into(), seqs: vec![second], seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        let seen = |caller: &CallerContext| list(&eng, caller, &[ActivityKind::Agent], false).items.into_iter().map(|i| (i.seq, i.seen)).collect::<Vec<_>>();
        assert_eq!(seen(&local("jo")), vec![(second, false), (first, true)], "the account's marks weren't carried over to jo");
        assert_eq!(seen(&local("sam")), vec![(second, true), (first, false)], "sam's own marks were written over");
        // (Once: what jo and the account mark after is each's own.)
        ask(&eng, &local("jo"), Request::ActivityMark { tree_id: "site".into(), seqs: vec![first], seen: Some(false), archived: None, counted_to: None, unread: None }).unwrap();
        ask(&eng, &account, Request::ActivityMark { tree_id: "site".into(), seqs: vec![second], seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();
        let again = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        let seen_again = list(&again, &local("jo"), &[ActivityKind::Agent], false).items.into_iter().map(|i| (i.seq, i.seen)).collect::<Vec<_>>();
        assert_eq!(seen_again, vec![(second, false), (first, false)], "carried over again after a restart");
        // (What jo does is jo's, known by this computer.)
        send(
            &again,
            &local("jo"),
            "b-1",
            "Look at the logs.",
            MessageEnvelope::Human { user: UserIdentity { handle: "jo".into(), email: String::new(), display_name: "jo".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } }, place: None },
        );
        let item = list(&again, &local("jo"), &[ActivityKind::People], false).items.remove(0);
        assert_eq!((item.line.as_str(), item.person.as_deref(), item.known_by, item.seen), ("jo wrote to b-1: Look at the logs.", Some("jo"), Some(KnownBy::ThisComputer), true));
        // (Two engines on one database: each ended whole before the other.)
        super::super::tests::ended(again);
        super::super::tests::ended(eng);
    }

    /// An unled agent's unknown-screen stall Activity item stays `Open` while the stall
    /// stands (including when another message arrives behind it) and turns `AsItStood` once
    /// the agent moves past it: its held `msg_ids` delivered, its live run seeing movement
    /// (prompt back while a draft still holds the message), or its run ending or starting
    /// again with a later lifecycle event.
    #[test]
    fn unknown_screen_stall_activity_item_follows_present() {
        let (eng, _dir) = test_engine();
        project(&eng, "site");
        let solo = AgentManifest::minimal("site", "solo", CliKind::Antigravity, "/srv/site");
        assert!(ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest: solo, start_now: false }).is_ok());
        eng.db.update_agent("site", "solo", |a| a.state = AgentState::Idle).unwrap();

        let ana = person("ana");
        let env = MessageEnvelope::Human {
            user: UserIdentity { handle: "ana".into(), email: String::new(), display_name: "ana".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } },
            place: None,
        };
        let stall_states = || -> Vec<(u64, ActivityState)> {
            list(&eng, &ana, &[ActivityKind::Agent], false)
                .items
                .into_iter()
                .filter(|i| i.by.as_deref() == Some("solo") && i.line.contains("unknown screen"))
                .map(|i| (i.seq, i.state))
                .collect()
        };

        // 1. Open while standing, even if another message arrives behind it.
        let m1 = eng.db.add_inbox_entry("site", "solo", "first held", &env, false, olo_armada_proto::InboxKind::Message, None).unwrap();
        let s1 = event(
            &eng,
            "solo",
            EventKind::DaemonNotice,
            "solo: 1 message kept behind an unknown screen after 100 delivery tries",
            serde_json::json!({ "unknown_screen_hold": true, "no_lead": true, "msg_ids": [m1.id] }),
        );
        assert_eq!(stall_states(), vec![(s1, ActivityState::Open)]);
        event(&eng, "solo", EventKind::PeerMessage, "another held message", serde_json::json!({ "text": "second" }));
        assert_eq!(stall_states(), vec![(s1, ActivityState::Open)]);

        // 2. Delivering the held `msg_ids` flips the item to `AsItStood` even without a later event.
        eng.db.take_kept("site", "solo", olo_armada_proto::DeliveryRoad::Typed, |_| true).unwrap();
        assert_eq!(stall_states(), vec![(s1, ActivityState::AsItStood)]);

        // 3. A second stall is `Open` while the older one stays `AsItStood`, and live movement
        //    (e.g. prompt returning behind a draft, message still kept) flips it to `AsItStood`.
        let m2 = eng.db.add_inbox_entry("site", "solo", "second held", &env, false, olo_armada_proto::InboxKind::Message, None).unwrap();
        let s2 = event(
            &eng,
            "solo",
            EventKind::DaemonNotice,
            "solo: 1 message kept behind an unknown screen after 100 delivery tries",
            serde_json::json!({ "unknown_screen_hold": true, "no_lead": true, "msg_ids": [m2.id] }),
        );
        let key = ("site".to_owned(), "solo".to_owned());
        eng.with_run(&key, |m| {
            m.unknown_screen_told = true;
            m.unknown_screen_seq = Some(s2);
        });
        assert_eq!(stall_states(), vec![(s2, ActivityState::Open), (s1, ActivityState::AsItStood)]);
        eng.unknown_screen_moved(&key);
        assert_eq!(stall_states(), vec![(s2, ActivityState::AsItStood), (s1, ActivityState::AsItStood)]);

        // 4. A third stall turns `AsItStood` when the run ends and stays `AsItStood` even if
        //    the agent starts again and reaches `Idle` with `m3` still undelivered.
        let m3 = eng.db.add_inbox_entry("site", "solo", "third held", &env, false, olo_armada_proto::InboxKind::Message, None).unwrap();
        let s3 = event(
            &eng,
            "solo",
            EventKind::DaemonNotice,
            "solo: 1 message kept behind an unknown screen after 100 delivery tries",
            serde_json::json!({ "unknown_screen_hold": true, "no_lead": true, "msg_ids": [m3.id] }),
        );
        assert_eq!(stall_states(), vec![(s3, ActivityState::Open), (s2, ActivityState::AsItStood), (s1, ActivityState::AsItStood)]);
        eng.db.update_agent("site", "solo", |a| a.state = AgentState::Stopped).unwrap();
        event(&eng, "solo", EventKind::AgentExited, "solo exited", serde_json::json!({ "code": 0 }));
        assert_eq!(stall_states(), vec![(s3, ActivityState::AsItStood), (s2, ActivityState::AsItStood), (s1, ActivityState::AsItStood)]);
        event(&eng, "solo", EventKind::AgentStarted, "solo started", serde_json::json!({}));
        eng.db.update_agent("site", "solo", |a| a.state = AgentState::Idle).unwrap();
        assert_eq!(stall_states(), vec![(s3, ActivityState::AsItStood), (s2, ActivityState::AsItStood), (s1, ActivityState::AsItStood)]);

        super::super::tests::ended(eng);
    }

    /// `Request::ActivityDetail` returns full untruncated words and answers across item kinds
    /// (open and person-answered questions/approvals/decisions, non-person Auto Approve
    /// resolutions, >300-char person messages and reminders from inbox, and >300-char agent
    /// events), refuses sibling agents, and clears `answered_known_by` for agents.
    #[test]
    fn activity_detail_returns_full_words_answers_and_enforces_access() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let (sam, ana) = (person_now("sam"), person_now("ana"));
        let b1 = agent_caller(&eng, "site", "b-1");
        let b2 = agent_caller(&eng, "site", "b-2");
        let lead = CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", "lead") };
        let detail = |caller: &CallerContext, seq: u64| match ask(&eng, caller, Request::ActivityDetail { tree_id: "site".into(), seq }) {
            Ok(ResponseData::ActivityDetail(d)) => Ok(d),
            Err(e) => Err(e),
            other => panic!("unexpected: {other:?}"),
        };

        // 1. Question: >300-char prompt and options, open then answered by sam with >260-char text.
        let long_prompt = format!("Should we migrate the payment queue before Friday? {}", "Details about rollover window and fallback path. ".repeat(7));
        assert!(long_prompt.len() > 300);
        let long_answer = format!("Yes, run the migration at 02:00 UTC with shadow traffic enabled. {}", "Keep old consumers alive for 48 hours. ".repeat(6));
        assert!(long_answer.len() > 260);
        let q = QuestionBox {
            question_id: "q-detail".into(),
            prompt: long_prompt.clone(),
            options: vec!["Migrate now".into(), "Wait for Monday".into()],
            queued: false,
            raised_at: now_ms(),
            dialog: None,
        };
        state(&eng, "c-1", AgentState::WaitingQuestion(q.clone()));
        let q_seq = event(&eng, "c-1", EventKind::QuestionNeeded, &format!("c-1 asks: {}", &long_prompt[..40]), serde_json::to_value(AgentState::WaitingQuestion(q)).unwrap());

        let open_q = detail(&ana, q_seq).unwrap();
        assert_eq!(open_q.body, long_prompt);
        assert_eq!(open_q.choices, vec!["Migrate now", "Wait for Monday"]);
        assert_eq!((open_q.answer, open_q.answered_by), (None, None));

        ask(&eng, &sam, Request::AnswerQuestion { tree_id: "site".into(), handle: "c-1".into(), question_id: "q-detail".into(), answer: long_answer.clone() }).unwrap();
        let ans_q = detail(&ana, q_seq).unwrap();
        assert_eq!(ans_q.body, long_prompt);
        assert_eq!(ans_q.answer, Some(DetailAnswer::Text { text: long_answer.clone() }));
        assert_eq!(ans_q.answered_by, Some(DetailAnsweredBy::Person { name: "sam".into(), known_by: Some(KnownBy::OwnKey) }));
        assert!(ans_q.answered_at_ms.is_some());

        // Lead agent sees the answer and who answered, never known_by; sibling c-1 is
        // outside b-2's scope and refused.
        let lead_q = detail(&lead, q_seq).unwrap();
        assert_eq!(lead_q.answer, Some(DetailAnswer::Text { text: long_answer.clone() }));
        assert_eq!(lead_q.answered_by, Some(DetailAnsweredBy::Person { name: "sam".into(), known_by: None }));
        assert!(detail(&b2, q_seq).unwrap_err().contains("forbidden"));

        // 2. Approval resolved by Auto Approve (non-person ApprovalResolved via Db::approval_resolution).
        let long_cmd = format!("cargo test --workspace -- {}", "--test-threads=1 ".repeat(22));
        let ab = ApprovalBox {
            approval_id: "ap-auto".into(),
            tool: Some("Bash".into()),
            command: Some(long_cmd.clone()),
            summary: "Run workspace test suite".into(),
            choices: vec![
                olo_armada_proto::ApprovalChoice { index: 1, label: "Yes".into(), changes_mode: false, safe_once: true, is_reject: false },
                olo_armada_proto::ApprovalChoice { index: 2, label: "No".into(), changes_mode: false, safe_once: false, is_reject: true },
            ],
            raw_box: String::new(),
            raised_at: now_ms(),
            reraise_count: 0,
            screen_key: String::new(),
            words_from: String::new(),
            shown_whole: true,
            unread: false,
        };
        let ap_seq = event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 asks approval", serde_json::to_value(AgentState::WaitingApproval(ab)).unwrap());
        event(&eng, "b-1", EventKind::ApprovalResolved, "approved by Auto Approve", serde_json::json!({ "approval_id": "ap-auto", "choice": 1, "by": "auto_approve", "answer": "yes" }));
        let ap_d = detail(&ana, ap_seq).unwrap();
        assert_eq!(ap_d.tool, Some(DetailTool::Named { name: "Bash".into() }));
        assert_eq!(ap_d.command.as_deref(), Some(long_cmd.as_str()));
        assert_eq!(ap_d.choices, vec!["1. Yes", "2. No"]);
        assert_eq!(ap_d.answer, Some(DetailAnswer::Yes));
        assert_eq!(ap_d.answered_by, Some(DetailAnsweredBy::AutoApprove));

        // 3. Decision: open, then moved by sam to Next (returned as BoardSection::Next).
        let long_dec = format!("Choose rollout region for phase two: {}", "Evaluate latency and compliance across EU and US nodes. ".repeat(6));
        assert!(long_dec.len() > 300);
        let Ok(ResponseData::Board(b)) = ask(&eng, &b1, Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: long_dec.clone(), owner: Some("b-1".into()) })
        else {
            panic!("board add failed")
        };
        let dec_id = b[0].id.clone();
        let dec_seq = list(&eng, &ana, &[ActivityKind::WantsYou], false).items.into_iter().find(|i| matches!(&i.target, ActivityTarget::Decision { entry_id } if entry_id == &dec_id)).unwrap().seq;
        assert_eq!(detail(&ana, dec_seq).unwrap().body, long_dec);
        ask(&eng, &sam, Request::BoardMove { tree_id: "site".into(), entry_id: dec_id.clone(), section: BoardSection::Next, owner: None }).unwrap();
        let dec_moved = detail(&ana, dec_seq).unwrap();
        assert_eq!(dec_moved.answer, Some(DetailAnswer::MovedTo { section: BoardSection::Next }));
        assert_eq!(dec_moved.answered_by, Some(DetailAnsweredBy::Person { name: "sam".into(), known_by: Some(KnownBy::OwnKey) }));

        // 4. People: >300-char message (resolved whole from inbox) and >300-char reminder.
        let long_msg = format!("Please inspect the retry backoff before merging: {}", "Verify jitter bounds and deadline propagation across streams. ".repeat(6));
        assert!(long_msg.len() > 300);
        let claims_sam = MessageEnvelope::Human { user: sam.user.clone().unwrap(), place: None };
        send(&eng, &sam, "b-1", &long_msg, claims_sam);
        let long_rem = format!("Check migration checksums after rebase: {}", "Compare both SQLite schemas and WAL checkpoints carefully. ".repeat(6));
        assert!(long_rem.len() > 300);
        ask(&eng, &sam, Request::ReminderAdd { agent_id: None, tree_id: "site".into(), handle: "b-1".into(), text: long_rem.clone(), give_now: false, place: None }).unwrap();

        let people = list(&eng, &ana, &[ActivityKind::People], false).items;
        let msg_item = people.iter().find(|i| i.line.starts_with("sam wrote to b-1:")).unwrap();
        assert!(msg_item.line.len() < long_msg.len(), "row line should stay compact");
        let msg_detail = detail(&ana, msg_item.seq).unwrap();
        assert_eq!(msg_detail.body, long_msg, "person message detail must return full untruncated inbox body");
        assert_eq!(msg_detail.notes, vec![DetailNote::ToAgent { handle: "b-1".into() }]);

        let rem_item = people.iter().find(|i| i.line.starts_with("sam added a reminder for b-1:")).unwrap();
        assert!(rem_item.line.len() < long_rem.len(), "reminder row line should stay compact");
        let rem_detail = detail(&ana, rem_item.seq).unwrap();
        assert_eq!(rem_detail.body, long_rem, "reminder detail must return full untruncated inbox body");
        assert_eq!(rem_detail.notes, vec![DetailNote::Agent { handle: "b-1".into() }]);

        // 5. Agent event: AgentIdle with >300-char last_message.
        let long_idle = format!("Finished refactoring the scheduler: {}", "All 42 unit tests and clippy checks passed cleanly. ".repeat(6));
        assert!(long_idle.len() > 300);
        let lead_id = eng.db.get_agent("site", "lead").unwrap().agent_id;
        let idle_seq = eng.emit("site", Some(&lead_id), Some("lead"), EventKind::AgentIdle, "lead finished".into(), serde_json::json!({}), Some(long_idle.clone())).unwrap().seq;
        let idle_detail = detail(&ana, idle_seq).unwrap();
        assert_eq!(idle_detail.body, long_idle);
    }

    /// `Request::ActivityDetail` returns structured typed data (`DetailTool`, `DetailAnswer`,
    /// `DetailAnsweredBy`, `DetailNote`) and never host-formatted English prose across every
    /// item kind so the desktop app words every fact through its 13 language catalogs.
    #[test]
    fn activity_detail_carries_typed_data_without_host_sentences() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let (sam, ana) = (person_now("sam"), person_now("ana"));
        let b1 = agent_caller(&eng, "site", "b-1");
        let detail = |seq: u64| match ask(&eng, &ana, Request::ActivityDetail { tree_id: "site".into(), seq }) {
            Ok(ResponseData::ActivityDetail(d)) => d,
            other => panic!("unexpected: {other:?}"),
        };
        let assert_no_host_prose = |d: &ActivityDetail, label: &str| {
            let wire = serde_json::to_string(d).unwrap();
            for forbidden in [
                "Folder trust",
                "Auto Approve",
                "Allow rule",
                "Its box was taller",
                "Read from the screen",
                "Exit code ",
                "Lost when the host",
                "Provider: ",
                "Folder: ",
                "Runs every ",
                "With 1 file",
                "With 2 files",
                "Attached files:",
                "Sent as harness",
                "Removed from ",
                "Section: ",
                "Owner: ",
                "Agent: ",
                "To b-1",
                "Moved to ",
                "Dismissed",
                "Pressed “",
                "Got It",
                "Resumed conversation",
                "Started a new conversation",
                "Choice ",
            ] {
                assert!(!wire.contains(forbidden), "{label}: host-made English sentence {forbidden:?} leaked into ActivityDetail wire JSON: {wire}");
            }
        };

        // FolderTrust approval, unread + hook_silent, resolved by policy_rule with choice index only.
        let ab = ApprovalBox {
            approval_id: "ap-trust".into(),
            tool: Some(olo_armada_proto::FOLDER_TRUST_TOOL.into()),
            command: None,
            summary: "Trust /srv/shop?".into(),
            choices: Vec::new(),
            raw_box: String::new(),
            raised_at: now_ms(),
            reraise_count: 0,
            screen_key: String::new(),
            words_from: "hook_silent".into(),
            shown_whole: false,
            unread: true,
        };
        let ap_seq = event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 asks folder trust", serde_json::to_value(AgentState::WaitingApproval(ab)).unwrap());
        event(&eng, "b-1", EventKind::ApprovalResolved, "auto-approved by rule", serde_json::json!({ "approval_id": "ap-trust", "choice": 3, "by": "policy_rule" }));
        let d_ap = detail(ap_seq);
        assert_eq!(d_ap.tool, Some(DetailTool::FolderTrust));
        assert_eq!(d_ap.notes, vec![DetailNote::BoxTaller, DetailNote::ReadFromScreen]);
        assert_eq!(d_ap.answered_by, Some(DetailAnsweredBy::AllowRule));
        assert_eq!(d_ap.answer, Some(DetailAnswer::Choice { index: 3 }));
        assert_no_host_prose(&d_ap, "folder_trust approval");

        // Dismissed decision -> DetailAnswer::Dismissed, People BoardUpdated -> RemovedFromSection.
        let Ok(ResponseData::Board(b)) = ask(&eng, &b1, Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: "Drop legacy API?".into(), owner: Some("b-1".into()) }) else {
            panic!("board add failed");
        };
        let dec_id = b[0].id.clone();
        let dec_seq = list(&eng, &ana, &[ActivityKind::WantsYou], false).items.into_iter().find(|i| matches!(&i.target, ActivityTarget::Decision { entry_id } if entry_id == &dec_id)).unwrap().seq;
        ask(&eng, &sam, Request::BoardRemove { tree_id: "site".into(), entry_id: dec_id.clone() }).unwrap();
        let d_dec = detail(dec_seq);
        assert_eq!(d_dec.answer, Some(DetailAnswer::Dismissed));
        assert_no_host_prose(&d_dec, "dismissed decision");

        let board_rm_seq = list(&eng, &ana, &[ActivityKind::People], false).items.into_iter().find(|i| i.line.contains("Drop legacy API?")).unwrap().seq;
        let d_board_rm = detail(board_rm_seq);
        assert_eq!(d_board_rm.notes, vec![DetailNote::RemovedFromSection { section: BoardSection::DecisionsForOwner }, DetailNote::Owner { owner: "b-1".into() }]);
        assert_no_host_prose(&d_board_rm, "people board remove");

        // AgentExited with exit code, AgentExited reconciled_on_startup, QuotaExhausted with provider, PinSourceSet with cwd & every_secs.
        let exit_seq = event(&eng, "b-1", EventKind::AgentExited, "b-1 exited (3)", serde_json::json!({ "code": 3 }));
        let d_exit = detail(exit_seq);
        assert!(d_exit.body.is_empty());
        assert_eq!(d_exit.notes, vec![DetailNote::ExitCode { code: 3 }]);
        assert_no_host_prose(&d_exit, "agent exited");

        let lost_seq = event(&eng, "b-1", EventKind::AgentExited, "b-1 lost on restart", serde_json::json!({ "reconciled_on_startup": true }));
        let d_lost = detail(lost_seq);
        assert!(d_lost.body.is_empty());
        assert_eq!(d_lost.notes, vec![DetailNote::LostOnRestart]);
        assert_no_host_prose(&d_lost, "agent lost on restart");

        let quota_seq = event(&eng, "b-1", EventKind::StateChanged, "b-1 out of quota", serde_json::json!({ "kind": "quota_exhausted", "detail": "Usage limit reached", "provider": "anthropic" }));
        let d_quota = detail(quota_seq);
        assert_eq!(d_quota.body, "Usage limit reached");
        assert_eq!(d_quota.notes, vec![DetailNote::Provider { provider: "anthropic".into() }]);
        assert_no_host_prose(&d_quota, "quota exhausted");

        let src_seq = event(&eng, "b-1", EventKind::PinSourceSet, "b-1 set source on checks", serde_json::json!({ "name": "checks", "command": ["make", "check"], "cwd": "/srv/shop", "every_secs": 60 }));
        let d_src = detail(src_seq);
        assert!(d_src.body.is_empty());
        assert_eq!(d_src.command.as_deref(), Some("make check"));
        assert_eq!(d_src.notes, vec![DetailNote::Folder { path: "/srv/shop".into() }, DetailNote::RunsEvery { secs: 60 }]);
        assert_no_host_prose(&d_src, "pin source set");

        // Conversation prompt resolved by resuming & starting new.
        let conv_seq = event(&eng, "b-1", EventKind::DaemonNotice, "b-1 conversation unsure", serde_json::json!({ "conversation_to_choose": true }));
        let conv_ans = sam.user.as_ref().unwrap().handle.clone();
        event(&eng, "b-1", EventKind::DaemonNotice, "sam chose conversation", serde_json::json!({ "by_person": conv_ans, "conversation_changed": true, "to": "sess-42" }));
        let d_conv = detail(conv_seq);
        assert!(d_conv.body.is_empty());
        assert_eq!(d_conv.answer, Some(DetailAnswer::ResumedConversation { conversation: "sess-42".into() }));
        assert_no_host_prose(&d_conv, "conversation resumed");

        // PinAsked answered with Got It.
        let ask_seq = event(&eng, "b-1", EventKind::PinAsked, "b-1 asks about pin", serde_json::json!({ "name": "release", "ask_id": "ask-1", "why": "Review checks" }));
        event(&eng, "b-1", EventKind::PersonActed, "sam acknowledged pin", serde_json::json!({ "by_person": "sam", "about": "pin-ask:ask-1", "did": "pin_got_it" }));
        let d_ask = detail(ask_seq);
        assert_eq!(d_ask.body, "Review checks");
        assert_eq!(d_ask.answer, Some(DetailAnswer::GotIt));
        assert_no_host_prose(&d_ask, "pin ask got it");
    }

    /// `Request::PinAction` stores no second copy of typed field `values` in the `peer_message`
    /// event payload (keeping only `msg_id`), while `Request::ActivityDetail` reads the owner's
    /// inbox message by `msg_id` and returns structured `DetailPinPress` (title, action, fields)
    /// without a host-made English heading.
    #[test]
    fn pin_action_event_keeps_no_values_copy_and_detail_reads_inbox() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let (sam, ana) = (person_now("sam"), person_now("ana"));
        let lead = agent_caller(&eng, "site", "lead");

        let view = serde_json::json!({
            "type": "column",
            "children": [
                { "type": "field", "id": "token_hint", "label": "Token hint" },
                { "type": "field", "id": "note", "label": "Note" },
                { "type": "button", "label": "Deploy", "action": "deploy" }
            ]
        });
        ask(
            &eng,
            &lead,
            Request::PinSet {
                tree_id: "site".into(),
                name: "release".into(),
                title: Some("Release Checks".into()),
                view: Some(view),
                data: None,
                owner: None,
                wide: None,
                pictures: None,
                look: false,
                kind: None,
                board: None,
            },
        )
        .unwrap();

        let secret_note = "Rotate staging key (do not duplicate into event log); braces } ok";
        let values = serde_json::json!({ "token_hint": "eu-west-2", "note": secret_note });
        ask(
            &eng,
            &sam,
            Request::PinAction { owner_id: None, expected_created_at: None, tree_id: "site".into(), name: "release".into(), action: "deploy".into(), values, attached: None, grid: None, ticked: None },
        )
        .unwrap();

        let people = list(&eng, &ana, &[ActivityKind::People], false).items;
        let press_item = people.iter().find(|i| i.line.contains("pressed “deploy” on the pin “Release Checks”")).expect("pin press item");
        let ev = eng.db.events_by_seqs("site", &[press_item.seq]).unwrap().into_iter().next().expect("peer_message event");
        assert!(ev.payload.get("values").is_none(), "PinAction must not store a second copy of values in the event payload: {}", ev.payload);
        assert!(!ev.payload.to_string().contains(secret_note), "typed pin field text leaked into event payload: {}", ev.payload);
        assert!(ev.payload.get("msg_id").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()), "event payload must keep msg_id");

        let Ok(ResponseData::ActivityDetail(d)) = ask(&eng, &ana, Request::ActivityDetail { tree_id: "site".into(), seq: press_item.seq }) else {
            panic!("ActivityDetail failed");
        };
        assert!(d.body.is_empty(), "pin press heading must be built in the app, not sent in detail.body: {:?}", d.body);
        assert_eq!(
            d.pin_press,
            Some(DetailPinPress {
                title: "Release Checks".into(),
                action: "deploy".into(),
                fields: vec![("token_hint".into(), "eu-west-2".into()), ("note".into(), secret_note.into())],
            })
        );
        assert_eq!(d.notes, vec![DetailNote::Agent { handle: "lead".into() }]);
    }

    /// `unknown_screen:HANDLE` returns typed `DetailUnknownScreen` (no host-made English prose,
    /// converting `"(screen is blank)"` to `screen_blank: true`), and narrows `screen_tail`,
    /// `screen_blank`, and `first_words` identically to `unknown_screen_event_as_seen`: full to
    /// people, the tree's lead, and agents strictly above the stalled agent; stripped for the
    /// stalled agent itself; forbidden to siblings.
    #[test]
    fn unknown_screen_detail_is_typed_and_narrowed_like_events() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let solo_m = AgentManifest::minimal("site", "solo", CliKind::Antigravity, "/srv/site");
        assert!(ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest: solo_m, start_now: false }).is_ok());

        let ana = person_now("ana");
        let lead = agent_caller(&eng, "site", "lead");
        let b1 = agent_caller(&eng, "site", "b-1");
        let b2 = agent_caller(&eng, "site", "b-2");
        let c1 = agent_caller(&eng, "site", "c-1");
        let solo = agent_caller(&eng, "site", "solo");
        let detail = |caller: &CallerContext, seq: u64| match ask(&eng, caller, Request::ActivityDetail { tree_id: "site".into(), seq }) {
            Ok(ResponseData::ActivityDetail(d)) => Ok(d),
            Err(e) => Err(e),
            other => panic!("unexpected: {other:?}"),
        };

        let s1 = event(
            &eng,
            "solo",
            EventKind::DaemonNotice,
            "solo: 2 messages kept behind an unknown screen after 100 delivery tries (oldest from kim, a person: Please check the staging rollout log). Inspect with `oa read site solo`",
            serde_json::json!({
                "unknown_screen_hold": true,
                "oldest_sender": {"kind":"person","name":"kim"},
                "tries": 100,
                "no_lead": true,
                "messages_kept": 2,
                "first_words": "Please check the staging rollout log",
                "screen_tail": "Workspace sign-in required\nCode: 8421",
            }),
        );
        let s2 = event(
            &eng,
            "solo",
            EventKind::DaemonNotice,
            "solo: 1 message kept behind an unknown screen after 100 delivery tries",
            serde_json::json!({
                "unknown_screen_hold": true,
                "no_lead": true,
                "messages_kept": 1,
                "first_words": "Wake up",
                "screen_tail": "(screen is blank)",
            }),
        );
        let s3 = event(
            &eng,
            "b-2",
            EventKind::DaemonNotice,
            "b-2: 1 message kept behind an unknown screen after 100 delivery tries",
            serde_json::json!({
                "unknown_screen_hold": true,
                "no_lead": true,
                "messages_kept": 1,
                "first_words": "Run bench",
                "screen_tail": "Unexpected modal",
            }),
        );

        let row = |caller: &CallerContext| list(&eng, caller, &[ActivityKind::Agent], false).items.into_iter().find(|i| i.seq == s1).unwrap();
        let watch = Request::Watch {
            tree_id: "site".into(),
            since: Some(s1 - 1),
            role_cursor: None,
            kinds: vec![EventKind::DaemonNotice],
            timeout_secs: 0,
            limit: 20,
            ack_seq: None,
            auto_ack: false,
            handles: vec!["solo".into()],
            full: false,
        };
        let Ok(ResponseData::Events { events, .. }) = ask(&eng, &solo, watch) else { panic!("watch failed") };
        let restricted = events.iter().find(|e| e.seq == s1).unwrap();
        assert!(!serde_json::to_string(restricted).unwrap().contains("kim"));
        assert_eq!(restricted.summary, "solo: 2 messages kept behind an unknown screen");
        let item = row(&ana);
        assert!(matches!(item.wording.as_deref(), Some(ActivityWording::UnknownScreen { sender: Some(_), excerpt: Some(_), .. })));
        assert!(!serde_json::to_string(&item).unwrap().contains("8421"));
        assert!(item.line.contains("kim, a person: Please check the staging rollout log"));
        assert_eq!(row(&lead).line, row(&ana).line);
        assert!(detail(&solo, s1).unwrap().unknown_screen.unwrap().first_words.is_empty());
        assert_eq!(row(&solo).line, restricted.summary, "Activity revealed the sender and message that Watch and the preview hid");

        // 1. Person gets full typed detail with no host-made English prose.
        let d_ana = detail(&ana, s1).unwrap();
        assert!(d_ana.body.is_empty(), "unknown_screen detail must stay typed, not English prose: {:?}", d_ana.body);
        assert_eq!(
            d_ana.unknown_screen,
            Some(DetailUnknownScreen {
                handle: "solo".into(),
                kept: 2,
                screen_tail: "Workspace sign-in required\nCode: 8421".into(),
                screen_blank: false,
                first_words: "Please check the staging rollout log".into(),
            })
        );
        let wire_s1 = serde_json::to_string(&d_ana).unwrap();
        for forbidden in ["kept behind", "delivery tries", "Inspect with", "screen is blank"] {
            assert!(!wire_s1.contains(forbidden), "host prose {forbidden:?} leaked into unknown_screen detail: {wire_s1}");
        }

        // 2. Tree's lead sees full tail and first_words; stalled agent itself sees kept count
        //    alone (tail and first_words stripped, matching unknown_screen_event_as_seen);
        //    sibling c-1 is refused.
        let d_lead = detail(&lead, s1).unwrap();
        assert_eq!(d_lead.unknown_screen, d_ana.unknown_screen);

        let d_solo = detail(&solo, s1).unwrap();
        assert_eq!(
            d_solo.unknown_screen,
            Some(DetailUnknownScreen { handle: "solo".into(), kept: 2, screen_tail: String::new(), screen_blank: false, first_words: String::new() })
        );
        assert!(detail(&c1, s1).unwrap_err().contains("forbidden"));

        // 3. Blank screen placeholder becomes typed `screen_blank: true` for person/lead and is
        //    cleared on narrowing for the stalled agent itself.
        let d_blank_ana = detail(&ana, s2).unwrap();
        assert_eq!(
            d_blank_ana.unknown_screen,
            Some(DetailUnknownScreen { handle: "solo".into(), kept: 1, screen_tail: String::new(), screen_blank: true, first_words: "Wake up".into() })
        );
        assert!(!serde_json::to_string(&d_blank_ana).unwrap().contains("screen is blank"));
        let d_blank_solo = detail(&solo, s2).unwrap();
        assert_eq!(
            d_blank_solo.unknown_screen,
            Some(DetailUnknownScreen { handle: "solo".into(), kept: 1, screen_tail: String::new(), screen_blank: false, first_words: String::new() })
        );

        // 4. Agent strictly above the stalled agent (`b-1` above `b-2`, not tree owner) sees
        //    full tail and first_words; `b-2` itself has them stripped; sibling `c-1` is refused.
        let d_above = detail(&b1, s3).unwrap();
        assert_eq!(d_above.unknown_screen.as_ref().map(|u| u.screen_tail.as_str()), Some("Unexpected modal"));
        assert_eq!(d_above.unknown_screen.as_ref().map(|u| u.first_words.as_str()), Some("Run bench"));
        let d_self = detail(&b2, s3).unwrap();
        assert_eq!(
            d_self.unknown_screen,
            Some(DetailUnknownScreen { handle: "b-2".into(), kept: 1, screen_tail: String::new(), screen_blank: false, first_words: String::new() })
        );
        assert!(detail(&c1, s3).unwrap_err().contains("forbidden"));

        super::super::tests::ended(eng);
    }

    #[test]
    fn older_activity_without_an_agent_id_follows_only_the_recorded_handle() {
        let (eng, dir) = test_engine();
        site(&eng);
        // A host that predates Activity saved only the handle on these events.
        let old = |kind: EventKind, payload: serde_json::Value| {
            eng.db.with_conn(|c| {
                c.execute(
                    "INSERT INTO events(ts,tree_id,handle,kind,summary,payload_json) VALUES(?1,'site','b-2',?2,'earlier',?3)",
                    rusqlite::params![now_ms(), serde_json::to_string(&kind).unwrap(), payload.to_string()],
                )
                .unwrap();
                c.last_insert_rowid() as u64
            })
        };
        let file = old(EventKind::FileSent, serde_json::json!({"item_id":"first","name":"first.txt","size":3}));
        let pin = old(EventKind::PinAdded, serde_json::json!({"name":"plan","title":"Plan"}));
        // Pin requests already had an Activity category when they first shipped.
        let attention = eng
            .db
            .append_event(
                "site",
                None,
                Some("b-2"),
                EventKind::PinAsked,
                "earlier",
                serde_json::json!({
                    "name":"plan","title":"Plan","ask_id":"check","why":"Read this"
                }),
                None,
            )
            .unwrap()
            .seq;
        let job = old(
            EventKind::JobFinished,
            serde_json::json!({
                "job_id":"build","tree_id":"site","requested_by":"b-2","name":"build","command":["make"],"cwd":"/srv/site",
                "status":"failed","exit_code":1,"created_at":1,"started_at":1,"finished_at":2
            }),
        );
        let saved = old(EventKind::FileSent, serde_json::json!({"item_id":"second","name":"second.txt","size":3}));
        eng.db
            .save_delivery(
                &serde_json::from_value(serde_json::json!({
                    "item_id":"second","tree_id":"site","from_handle":"b-2","from_agent_id":"removed-agent",
                    "at_ms":1,"name":"second.txt","size":3,"sha256":"fixture"
                }))
                .unwrap(),
            )
            .unwrap();
        eng.db.mark_activity("site", "ana", &[file], Some(true), None, None).unwrap();
        super::super::tests::ended(eng);

        let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        let mut state = crate::db::FillState::default();
        while eng.db.fill_activity_step(&mut state, 2).unwrap() {}
        while eng.db.fill_activity_text_step(2).unwrap() {}
        let read = |who: &str| CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", who) };
        let kinds = &[ActivityKind::File, ActivityKind::Pin, ActivityKind::WantsYou, ActivityKind::Job];
        let ana = list(&eng, &person("ana"), kinds, false);
        assert_eq!(ana.items.len(), 5);
        assert!(ana.items.iter().all(|item| item.seen == (item.seq == file)));
        assert_eq!(found(&list(&eng, &read("lead"), kinds, false)), found(&ana));
        let visible = |who: &str| {
            let caller = read(who);
            let ids = [file, pin, attention, job, saved];
            let show = Request::ActivityShow { tree_id: "site".into(), seqs: ids.to_vec() };
            let ResponseData::ActivityShown(shown) = ask(&eng, &caller, show).unwrap() else { panic!() };
            let detail = ids.map(|seq| ask(&eng, &caller, Request::ActivityDetail { tree_id: "site".into(), seq }).is_ok());
            let request = Request::Watch {
                tree_id: "site".into(),
                since: Some(0),
                kinds: vec![EventKind::JobFinished],
                role_cursor: None,
                timeout_secs: 0,
                limit: 10,
                ack_seq: None,
                auto_ack: false,
                handles: vec![],
                full: false,
            };
            let ResponseData::Events { events, .. } = ask(&eng, &caller, request).unwrap() else { panic!() };
            assert_eq!(events.len(), 1);
            let job: JobRecord = serde_json::from_value(events[0].payload.clone()).unwrap();
            (list(&eng, &caller, kinds, false).items.len(), shown.missing.len(), detail, !job.command.is_empty())
        };
        assert_eq!(visible("b-2"), (4, 1, [true, true, true, true, false], true));
        assert_eq!(visible("c-1"), (0, 5, [false; 5], false));
        assert_eq!(visible("b-1"), (0, 5, [false; 5], false));
        super::super::tests::ended(eng);
    }

    #[test]
    fn a_job_in_watch_keeps_its_command_from_siblings_and_replacements() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let mut job: JobRecord = serde_json::from_value(serde_json::json!({
            "job_id":"job-1", "tree_id":"site", "requested_by":"b-2", "name":"build", "command":["make","release"],
            "cwd":"/srv/site", "output_path":_dir.join("build.log"), "status":"running", "created_at":1, "started_at":1,
        }))
        .unwrap();
        for kind in [EventKind::JobStarted, EventKind::JobAsking, EventKind::JobAsking, EventKind::JobFinished] {
            if kind == EventKind::JobAsking {
                job.asking = !job.asking;
            } else if kind == EventKind::JobFinished {
                job.status = JobStatus::Succeeded;
                job.finished_at = Some(2);
            }
            eng.db.save_job(&job).unwrap();
            eng.db.append_event("site", None, Some("b-2"), kind, "build", serde_json::to_value(&job).unwrap(), None).unwrap();
        }
        let visible = |who: &str| {
            let caller = CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", who) };
            let request = Request::Watch {
                tree_id: "site".into(),
                since: Some(0),
                role_cursor: None,
                kinds: vec![EventKind::JobStarted, EventKind::JobAsking, EventKind::JobFinished],
                timeout_secs: 0,
                limit: 10,
                ack_seq: None,
                auto_ack: false,
                handles: vec![],
                full: false,
            };
            let ResponseData::Events { events, .. } = ask(&eng, &caller, request).unwrap() else { panic!() };
            assert_eq!(events.len(), 4);
            let seen: Vec<JobRecord> = events.into_iter().map(|e| serde_json::from_value(e.payload).unwrap()).collect();
            assert_eq!((seen[1].asking, seen[2].asking, seen[3].status), (true, false, JobStatus::Succeeded));
            seen.iter().map(|j| !j.command.is_empty() || !j.cwd.is_empty() || j.output_path.is_some()).collect::<Vec<_>>()
        };
        assert_eq!(visible("b-1"), [true; 4]);
        let sibling = visible("c-1");
        let mut manifest = eng.db.get_agent("site", "b-2").unwrap().manifest;
        manifest.parent_handle = Some("c-1".into());
        ask(&eng, &CallerContext::operator(), Request::AgentPrune { tree_id: "site".into(), handle: "b-2".into(), agent_id: None }).unwrap();
        ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest, start_now: false }).unwrap();
        assert_eq!(visible("lead"), [true; 4]);
        assert_eq!([sibling, visible("b-2"), visible("c-1")], [[false; 4]; 3]);
        super::super::tests::ended(eng);
    }

    #[test]
    fn file_job_and_pin_history_stays_with_the_agent_that_wrote_it() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let rows = |label: &str| {
            let file = event(&eng, "b-2", EventKind::FileSent, "sent", serde_json::json!({ "item_id": label, "name": label, "size": 3 }));
            let pin = event(&eng, "b-2", EventKind::PinAdded, "pin", serde_json::json!({ "name": label, "title": label }));
            let job: JobRecord = serde_json::from_value(serde_json::json!({
                "job_id":label, "tree_id":"site", "requested_by":"b-2", "name":label, "command":["false"], "cwd":"/srv/site",
                "status":"failed", "exit_code":1, "created_at":1, "started_at":1, "finished_at":2
            }))
            .unwrap();
            eng.db.save_job(&job).unwrap();
            // The job runner writes the requesting handle and the job ID.
            let end = eng.emit("site", None, Some("b-2"), EventKind::JobFinished, "job failed".into(), serde_json::to_value(job).unwrap(), None).unwrap();
            [file, pin, end.seq]
        };
        let read = |name: &str| CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", name) };
        let kinds = &[ActivityKind::File, ActivityKind::Job, ActivityKind::Pin];
        let listed = |who: &CallerContext| found(&list(&eng, who, kinds, false));
        let old = rows("earlier");
        assert_eq!(listed(&read("b-1")).len(), 3);
        assert!(listed(&read("c-1")).is_empty());
        let person = person("ana");
        ask(&eng, &person, Request::ActivityMark { tree_id: "site".into(), seqs: old.to_vec(), seen: Some(true), archived: None, counted_to: None, unread: None }).unwrap();

        let mut next = eng.db.get_agent("site", "b-2").unwrap().manifest;
        next.parent_handle = Some("c-1".into());
        for request in [Request::AgentPrune { tree_id: "site".into(), handle: "b-2".into(), agent_id: None }, Request::AgentUpsert { manifest: next, start_now: false }] {
            ask(&eng, &CallerContext::operator(), request).unwrap();
        }
        let current = rows("current");
        for who in [&read("b-2"), &read("c-1")] {
            assert_eq!(listed(who), current.into_iter().rev().collect::<Vec<_>>(), "a new agent inherited someone else's history");
            assert!(search(&eng, who, "earlier", None).unwrap().items.is_empty());
            let show = Request::ActivityShow { tree_id: "site".into(), seqs: old.to_vec() };
            let ResponseData::ActivityShown(shown) = ask(&eng, who, show).unwrap() else { panic!() };
            assert_eq!(shown.missing, old);
            for seq in old {
                assert!(ask(&eng, who, Request::ActivityDetail { tree_id: "site".into(), seq }).unwrap_err().contains("forbidden"));
            }
        }
        assert_eq!(listed(&read("lead")).len(), 6);
        let page = list(&eng, &person, kinds, false);
        assert_eq!(page.items.len(), 6);
        assert!(page.items.iter().all(|item| item.seen == old.contains(&item.seq)));
        super::super::tests::ended(eng);
    }

    /// What a stall's notice quotes of an agent since removed is not for the agent above
    /// another made in its name: neither the screen, the words nor who wrote them, in Watch, the
    /// list or the preview. The project's lead reads them still, and that other agent's own
    /// stall is read by the agent above it. (Fault: a message to one agent read by the parent of
    /// the next of its name.)
    #[test]
    fn a_removed_agents_stall_is_not_read_by_the_parent_of_the_next_of_its_name() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let stall = |words: &str, tail: &str| {
            let payload = serde_json::json!({
                "unknown_screen_hold": true, "no_lead": true, "messages_kept": 1, "msg_ids": ["m-1"],
                "oldest_sender": {"kind":"person","name":"kim"}, "first_words": words, "screen_tail": tail,
            });
            event(&eng, "b-2", EventKind::DaemonNotice, &format!("b-2: 1 message kept behind an unknown screen after 100 delivery tries (oldest from kim, a person: {words})"), payload)
        };
        // (What `of` reads of stall `seq`, all of it: the event, its row and its preview.)
        let read = |of: &str, seq: u64| {
            let caller = CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", of) };
            let watch = Request::Watch {
                tree_id: "site".into(),
                since: Some(seq - 1),
                role_cursor: None,
                kinds: vec![EventKind::DaemonNotice],
                timeout_secs: 0,
                limit: 1,
                ack_seq: None,
                auto_ack: false,
                handles: Vec::new(),
                full: false,
            };
            let Ok(ResponseData::Events { events, .. }) = ask(&eng, &caller, watch) else { panic!("watch failed") };
            let row = list(&eng, &caller, &[ActivityKind::Agent], false).items.into_iter().find(|i| i.seq == seq).expect("its row");
            let Ok(ResponseData::ActivityDetail(detail)) = ask(&eng, &caller, Request::ActivityDetail { tree_id: "site".into(), seq }) else { panic!("no preview") };
            [serde_json::to_string(&events), serde_json::to_string(&row), serde_json::to_string(&detail)].map(Result::unwrap)
        };
        let quoted = |read: &[String; 3]| ["kim", "staging", "8421"].map(|word| read.iter().any(|part| part.contains(word)));
        let old = stall("Check the staging log", "Code: 8421");
        assert_eq!((quoted(&read("b-1", old)), quoted(&read("lead", old))), ([true; 3], [true; 3]));

        let mut next = eng.db.get_agent("site", "b-2").unwrap().manifest;
        next.parent_handle = Some("c-1".into());
        for request in [Request::AgentPrune { tree_id: "site".into(), handle: "b-2".into(), agent_id: None }, Request::AgentUpsert { manifest: next, start_now: false }] {
            ask(&eng, &CallerContext::operator(), request).unwrap();
        }
        assert_eq!((quoted(&read("c-1", old)), quoted(&read("lead", old))), ([false; 3], [true; 3]));
        let new = stall("Check the staging log", "Code: 8421");
        assert_eq!(quoted(&read("c-1", new)), [true; 3], "its own agent's stall is kept from it");
        super::super::tests::ended(eng);
    }

    /// What a search of `site`'s Activity for `text` finds, as `caller` asks it (`when:` by
    /// UTC), in `sort`'s order.
    fn search(eng: &Arc<ArmadaEngine>, caller: &CallerContext, text: &str, sort: Option<ActivitySort>) -> Result<ActivityPage, String> {
        let find = ActivityFind::parse(text, now_ms(), |_| 0)?;
        match ask(
            eng,
            caller,
            Request::ActivitySearch { tree_id: "site".into(), find, kinds: Vec::new(), archived: false, before_seq: None, limit: 0, news_after: None, sort, skip: 0, counts: false, fresh: Vec::new() },
        )? {
            ResponseData::Activity(page) => Ok(page),
            other => panic!("no page: {other:?}"),
        }
    }

    fn found(page: &ActivityPage) -> Vec<u64> {
        page.items.iter().map(|i| i.seq).collect()
    }

    /// A search reaches the whole history the tree keeps, past the newest 5,000 a list
    /// reaches: by words anywhere in an item, a phrase, words left out, who did it and when,
    /// an approval asked again found once (its newest asking, as the list has it), at most
    /// the newest 5,000 and said so where more match, in the order asked. An agent finds
    /// only what it may see, and can't search by a person's marks.
    #[test]
    fn a_search_finds_the_whole_history_by_words_who_and_when() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let kim = person("kim");
        let old = event(&eng, "b-2", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "gone", "name": "Quarterly-Report.pdf", "size": 10 }));
        let asked = AgentState::WaitingApproval(ApprovalBox {
            approval_id: "ap-old".into(),
            tool: Some("Bash".into()),
            command: Some("cargo publish".into()),
            summary: "Bash".into(),
            choices: Vec::new(),
            raw_box: String::new(),
            raised_at: now_ms(),
            reraise_count: 0,
            screen_key: String::new(),
            words_from: String::new(),
            shown_whole: true,
            unread: false,
        });
        event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 asks to run: cargo publish", serde_json::to_value(&asked).unwrap());
        let again = event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 asks to run: cargo publish", serde_json::to_value(&asked).unwrap());
        let agent = eng.db.get_agent("site", "c-1").unwrap();
        for _ in 0..ACTIVITY_REACH + 1 {
            eng.db.append_event("site", Some(&agent.agent_id), Some("c-1"), EventKind::AgentExited, "c-1 exited with code 1", serde_json::json!({ "code": 1 }), None).unwrap();
        }
        let recent = event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "gone-too", "name": "quarterly-notes.txt", "size": 4 }));
        assert!(eng.db.activity_reach("site", "kim", ACTIVITY_REACH).unwrap().iter().all(|r| r.seq != old && r.seq != again), "the list still reaches them");
        let find = |text: &str| search(&eng, &kim, text, None).unwrap();
        let page = find("QUARTERLY");
        assert_eq!((found(&page), page.total, page.found), (vec![recent, old], 2, Some(ActivityFound { capped: false, reading: None })));
        assert_eq!(found(&find("\"sent quarterly-report\" who:b-2")), vec![old]);
        assert_eq!(found(&find("quarterly who:b-1,b-api")), vec![recent]);
        assert_eq!(found(&find("quarterly -report")), vec![recent]);
        assert_eq!(found(&find("quarterly when:today")), vec![recent, old]);
        assert_eq!(found(&find("quarterly when:yesterday")), Vec::<u64>::new());
        assert_eq!(found(&find("cargo publish")), vec![again]);
        // (Its kind and who as the app's filters say them; who: is by:'s other name.)
        assert_eq!(found(&find("quarterly kind:files by:b-2")), vec![old]);
        assert_eq!(found(&find("quarterly kind:pins")), Vec::<u64>::new());
        assert_eq!(found(&find("publish kind:wants-you")), vec![again]);
        let by_who = search(&eng, &kim, "quarterly", Some(ActivitySort { by: ActivitySortBy::Who, up: false })).unwrap();
        assert_eq!(found(&by_who), vec![old, recent]);
        let all = find("exited");
        assert_eq!((all.total as usize, all.items.len(), all.more, all.found.map(|f| f.capped)), (FIND_MOST, ACTIVITY_PAGE_MAX as usize, true, Some(true)));
        // (An agent: what it and those below it did; a person's marks refused.)
        let b1 = agent_caller(&eng, "site", "b-1");
        assert_eq!(found(&search(&eng, &b1, "quarterly", None).unwrap()), vec![recent, old]);
        let c1 = agent_caller(&eng, "site", "c-1");
        assert_eq!(found(&search(&eng, &c1, "quarterly", None).unwrap()), Vec::<u64>::new());
        assert!(search(&eng, &b1, "quarterly is:new", None).unwrap_err().contains("persons_marks"));
        assert_eq!(found(&find("quarterly is:new")), vec![recent, old]);
        ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: vec![old], seen: Some(true), archived: None, unread: None, counted_to: None }).unwrap();
        assert_eq!(found(&find("quarterly is:new")), vec![recent]);
        assert_eq!(found(&find("quarterly is:seen")), vec![old]);
        ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: vec![old], seen: None, archived: Some(true), unread: None, counted_to: None }).unwrap();
        assert_eq!(found(&find("quarterly")), vec![recent]);
        assert_eq!(found(&find("quarterly kind:archived")), vec![old]);
        assert_eq!(found(&find("quarterly kind:files,archived")), vec![old]);
        super::super::tests::ended(eng);
    }

    /// Past the newest 5,000 items: a search of a kind alone, or of the archived, finds the
    /// older ones too; the counts beside the filters, and what a search found is said to be
    /// of, are of the whole history, those a list reaches and those it doesn't; an old item
    /// kept unread is listed and counted, and one only found says that the tab's count hasn't
    /// it; and a search's own kinds are held with those asked beside it, both naming kinds
    /// refused. (Faults: Show ▸ Files left out a file 5,000 items back; "1 of 0"; an old item
    /// kept unread left the tab's count at the next list; `--archived` lost beside `kind:`.)
    #[test]
    fn past_the_list_a_kind_is_found_and_the_counts_are_whole() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let kim = person_now("kim");
        let file = |handle: &str, id: &str| event(&eng, handle, EventKind::FileSent, "sent", serde_json::json!({ "item_id": id, "name": format!("{id}.txt"), "size": 3 }));
        let (old, older) = (file("b-2", "old"), file("b-2", "older"));
        // (A decision still open, past the list's reach and listed all the same: counted once.)
        ask(&eng, &agent_caller(&eng, "site", "b-1"), Request::BoardAdd { tree_id: "site".into(), section: BoardSection::DecisionsForOwner, text: "Ship on Friday?".into(), owner: None }).unwrap();
        let agent = eng.db.get_agent("site", "c-1").unwrap();
        for _ in 0..ACTIVITY_REACH {
            eng.db.append_event("site", Some(&agent.agent_id), Some("c-1"), EventKind::AgentExited, "c-1 exited with code 1", serde_json::json!({ "code": 1 }), None).unwrap();
        }
        let recent = file("b-1", "recent");
        let ask_for = |text: &str, kinds: &[ActivityKind], archived: bool| {
            let find = ActivityFind::parse(text, now_ms(), |_| 0).unwrap();
            let request = Request::ActivitySearch {
                tree_id: "site".into(),
                find,
                kinds: kinds.to_vec(),
                archived,
                before_seq: None,
                limit: 0,
                news_after: None,
                sort: None,
                skip: 0,
                counts: true,
                fresh: Vec::new(),
            };
            match ask(&eng, &kim, request) {
                Ok(ResponseData::Activity(page)) => Ok(page),
                Ok(other) => panic!("no page: {other:?}"),
                Err(why) => Err(why),
            }
        };
        let mark = |seq: u64, seen: Option<bool>, archived: Option<bool>, unread: Option<bool>| {
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs: vec![seq], seen, archived, unread, counted_to: None }).unwrap();
        };
        let files = ask_for("kind:files", &[], false).unwrap();
        assert_eq!(found(&files), vec![recent, older, old]);
        // (What is past the reach is counted on a thread, no list waiting for it; the apps are
        // told as it ends, and ask again.)
        let pushes = eng.subscribe_push();
        let counted = |text: &str| loop {
            if let Some(counts) = ask_for(text, &[], false).unwrap().counts {
                break counts;
            }
            while !matches!(pushes.recv_timeout(Duration::from_secs(75)).expect("no word of the counts"), ServerPush::ActivityRead { read, of } if read >= of) {}
        };
        let count = |text: &str| {
            let c = counted(text);
            let of = |kind: ActivityKind| c.kinds.iter().find(|(k, _)| *k == kind).map_or(0, |(_, n)| *n);
            let by = |who: &str| c.by.iter().find(|(w, _)| w == who).map_or(0, |(_, n)| *n);
            (c.all as usize, of(ActivityKind::File), of(ActivityKind::WantsYou), by("b-2"), by("c-1") as usize, c.archived)
        };
        assert_eq!(count("kind:files"), (ACTIVITY_REACH + 4, 3, 1, 2, ACTIVITY_REACH, 0));
        let all = counted("");
        assert_eq!(all.kinds.iter().map(|(_, n)| n).sum::<u32>(), all.all, "each item of one kind");
        mark(older, None, Some(true), None);
        assert_eq!((found(&ask_for("kind:archived", &[], false).unwrap()), count("kind:archived")), (vec![older], (ACTIVITY_REACH + 3, 2, 1, 1, ACTIVITY_REACH, 1)));
        // (Kinds asked beside the search, and in it.)
        assert_eq!(found(&ask_for("kind:files older", &[], true).unwrap()), vec![older]);
        assert_eq!(found(&ask_for("kind:archived", &[ActivityKind::File], false).unwrap()), vec![older]);
        assert_eq!(found(&ask_for("kind:archived", &[ActivityKind::Pin], false).unwrap()), Vec::<u64>::new());
        assert!(ask_for("kind:pins", &[ActivityKind::File], false).unwrap_err().contains("bad_find"));
        // (An old one, unseen: found, and no part of the tab's count, till it is kept unread.)
        let uncounted = |page: &ActivityPage, seq: u64| serde_json::to_value(page.items.iter().find(|i| i.seq == seq).expect("not listed")).unwrap()["uncounted"] == serde_json::json!(true);
        assert_eq!((uncounted(&files, old), uncounted(&files, recent)), (true, false));
        let before = list(&eng, &kim, &[], false);
        assert!(list(&eng, &kim, &[ActivityKind::File], false).items.iter().all(|i| i.seq != old));
        mark(old, Some(false), None, Some(true));
        let after = list(&eng, &kim, &[], false);
        assert_eq!((after.unseen, after.total), (before.unseen + 1, before.total + 1));
        let kept = list(&eng, &kim, &[ActivityKind::File], false);
        assert_eq!((found(&kept), uncounted(&kept, old)), (vec![recent, old], false));
        assert_eq!(count("kind:files").0, ACTIVITY_REACH + 3, "one listed for being kept unread is counted once");
        mark(old, Some(true), None, Some(false));
        assert_eq!(list(&eng, &kim, &[], false).unseen, before.unseen);
        // (Counted before, and right after what is old changes: the decision asked again is one
        // still; brought back, the archived file is listed; gone by its age, a file isn't.)
        let decision = list(&eng, &kim, &[ActivityKind::WantsYou], false).items[0].seq;
        let asking = eng.db.events_by_seqs("site", &[decision]).unwrap().remove(0);
        eng.db.append_event("site", asking.agent_id.as_deref(), asking.handle.as_deref(), asking.kind, asking.summary, asking.payload, None).unwrap();
        assert_eq!(count("kind:files"), (ACTIVITY_REACH + 3, 2, 1, 1, ACTIVITY_REACH, 1), "asked again");
        mark(older, None, Some(false), None);
        assert_eq!(count("kind:files"), (ACTIVITY_REACH + 4, 3, 1, 2, ACTIVITY_REACH, 0), "brought back");
        eng.db.with_conn(|c| c.execute("UPDATE events SET ts = 1 WHERE seq = ?1", [old as i64]).unwrap());
        assert_eq!(eng.db.purge_retention("site", 2).unwrap().0, 1);
        assert_eq!(count("kind:files"), (ACTIVITY_REACH + 3, 2, 1, 1, ACTIVITY_REACH, 0), "removed by its age");
        // A replacement must not inherit the older file in the filter count.
        let manifest = eng.db.get_agent("site", "b-2").unwrap().manifest;
        ask(&eng, &CallerContext::operator(), Request::AgentPrune { tree_id: "site".into(), handle: "b-2".into(), agent_id: None }).unwrap();
        ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest, start_now: false }).unwrap();
        assert_eq!(count("kind:files").1, 2);
        let files = Request::ActivitySearch {
            tree_id: "site".into(),
            find: ActivityFind::parse("kind:files", now_ms(), |_| 0).unwrap(),
            kinds: Vec::new(),
            archived: false,
            before_seq: None,
            limit: 0,
            news_after: None,
            sort: None,
            skip: 0,
            counts: true,
            fresh: Vec::new(),
        };
        let ResponseData::Activity(page) = ask(&eng, &agent_caller(&eng, "site", "b-2"), files).unwrap() else { panic!() };
        assert!(page.counts.unwrap().kinds.iter().all(|(kind, _)| *kind != ActivityKind::File));
        assert!(page.items.is_empty());
        super::super::tests::ended(eng);
    }

    #[test]
    fn older_activity_counts_separate_unattributed_pin_requests_from_other_questions() {
        let (eng, _dir) = test_engine();
        site(&eng);
        for (kind, data) in [
            (EventKind::PinAsked, serde_json::json!({"ask_id":"again","name":"plan","title":"Plan","why":"Check"})),
            (EventKind::DecisionAsked, serde_json::json!({"entry_id":"ordinary","text":"Ship?"})),
            (EventKind::FileSent, serde_json::json!({"item_id":"old","name":"old.txt","size":3})),
        ] {
            eng.db.append_event("site", None, Some("b-2"), kind, "earlier", data, None).unwrap();
        }
        // Push both questions below the list into its older filter counts.
        let last = event(&eng, "c-1", EventKind::AgentExited, "exited", serde_json::json!({"code":1}));
        eng.db.with_conn(|c| {
            let columns: String = c.query_row("SELECT group_concat(name) FROM pragma_table_info('events') WHERE name <> 'seq'", [], |r| r.get(0)).unwrap();
            let sql = format!("INSERT INTO events({columns}) WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < ?1) SELECT {columns} FROM events JOIN k WHERE seq = ?2");
            c.execute(&sql, rusqlite::params![ACTIVITY_REACH as i64, last as i64]).unwrap();
        });
        let counts = |who| {
            let caller = CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", who) };
            let pushes = eng.subscribe_push();
            loop {
                let request = Request::ActivityList { tree_id: "site".into(), kinds: vec![], archived: false, before_seq: None, limit: 1, news_after: None, sort: None, skip: 0, counts: true };
                let ResponseData::Activity(page) = ask(&eng, &caller, request).unwrap() else { panic!() };
                if let Some(counts) = page.counts {
                    return [ActivityKind::WantsYou, ActivityKind::File].map(|kind| counts.kinds.iter().find(|(k, _)| *k == kind).map_or(0, |(_, n)| *n));
                }
                while !matches!(pushes.recv_timeout(Duration::from_secs(75)).unwrap(), ServerPush::ActivityRead { read, of } if read >= of) {}
            }
        };
        assert_eq!(counts("b-2"), [2, 1]);
        assert_eq!(counts("lead"), [2, 1]);
        assert_eq!(counts("b-1"), [1, 0]);
        super::super::tests::ended(eng);
    }

    /// The items older than the list reaches are counted by a thread, and no list waits for
    /// it: not the first, nor one long after, with more come below than one step counts; what
    /// little came is counted with the list. What a person archives in another project
    /// meanwhile spoils nothing, and what they archive in this one is in the counts kept.
    /// (Faults: 100,000 items come since were counted before the list was answered; an archive
    /// in any project threw away what the thread had counted, so that a busy host's counts
    /// never came; a count that an archive passed was kept as it was before.)
    #[test]
    fn older_items_are_counted_apart_from_the_list_and_spoiled_by_their_own_changes_alone() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (eng, _dir) = test_engine();
        site(&eng);
        project(&eng, "yard");
        let kim = person_now("kim");
        let first = event(&eng, "c-1", EventKind::AgentExited, "c-1 exited with code 1", serde_json::json!({ "code": 1 }));
        let elsewhere = eng.db.append_event("yard", None, None, EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-1", "name": "a.txt", "size": 3 }), None).unwrap().seq;
        // (As many more of the first as a host writes in a month, at once.)
        let columns: String = eng.db.with_conn(|c| c.query_row("SELECT group_concat(name) FROM pragma_table_info('events') WHERE name <> 'seq'", [], |r| r.get(0)).unwrap());
        let more = |n: usize| {
            let sql = format!("INSERT INTO events({columns}) WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < ?1) SELECT {columns} FROM events JOIN k WHERE seq = ?2");
            assert_eq!(eng.db.with_conn(|c| c.execute(&sql, rusqlite::params![n as i64, first as i64]).unwrap()), n);
        };
        let counts = || match ask(
            &eng,
            &kim,
            Request::ActivityList { tree_id: "site".into(), kinds: Vec::new(), archived: false, before_seq: None, limit: 1, news_after: None, sort: None, skip: 0, counts: true },
        ) {
            Ok(ResponseData::Activity(page)) => page.counts.map(|c| (c.all as usize, c.archived as usize)),
            other => panic!("no page: {other:?}"),
        };
        let archive = |tree: &str, seq: u64, archived: bool| {
            ask(&eng, &kim, Request::ActivityMark { tree_id: tree.into(), seqs: vec![seq], seen: None, archived: Some(archived), unread: None, counted_to: None }).unwrap()
        };
        let pushes = eng.subscribe_push();
        let counted = || while !matches!(pushes.recv_timeout(Duration::from_secs(75)).expect("no word of the counts"), ServerPush::ActivityRead { read, of } if read >= of) {};
        // The counts asked for, and `archives` done over and over (a number each, till it says
        // it has done) from before the thread counts till it has.
        let meanwhile = |archives: &(dyn Fn(u64) -> bool + Sync)| {
            let ends = AtomicBool::new(false);
            std::thread::scope(|s| {
                let (begins, begun) = std::sync::mpsc::channel();
                let ends = &ends;
                s.spawn(move || {
                    archives(0);
                    begins.send(()).unwrap();
                    let _ = (1..).take_while(|n| !ends.load(Ordering::SeqCst) && archives(*n)).count();
                });
                begun.recv().unwrap();
                assert_eq!(counts(), None);
                counted();
                ends.store(true, Ordering::SeqCst);
            });
        };
        more(ACTIVITY_REACH + 30_000);
        assert_eq!(counts(), None, "the first list waited for the count");
        counted();
        more(100);
        let all = ACTIVITY_REACH + 30_101;
        assert_eq!(counts(), Some((all, 0)), "a few come since");
        more(25_000);
        assert_eq!(counts(), None, "a list waited for 25,000 to be counted");
        counted();
        assert_eq!(counts(), Some((all + 25_000, 0)));
        archive("site", elsewhere, true);
        assert_eq!(counts(), Some((all + 25_000, 0)), "a mark on nothing of this project's threw its counts away");
        more(25_000);
        let all = all + 50_000;
        meanwhile(&|n| {
            archive("yard", elsewhere, n % 2 == 0);
            true
        });
        assert_eq!(counts(), Some((all, 0)), "archives in another project spoiled the count");
        // (From the oldest up: the count may have read each already, or not.)
        let gone = std::sync::atomic::AtomicUsize::new(0);
        meanwhile(&|n| {
            archive("site", first + 2 + n, true);
            gone.fetch_add(1, Ordering::SeqCst) < 200
        });
        let gone = gone.into_inner();
        let now = loop {
            match counts() {
                Some(now) => break now,
                None => counted(),
            }
        };
        assert_eq!(now, (all - gone, gone), "what was archived as it was counted");
        super::super::tests::ended(eng);
    }

    /// Every word a row of the list shows finds that row: a file and its note, a pin and its
    /// run of changes, an approval, an agent's stop and one waiting for its person, a failed
    /// job, and what a person did. And the list's counts, what the search's filters show,
    /// say each kind and each who as the Who column does.
    #[test]
    fn every_word_a_row_shows_finds_it_and_the_counts_say_each_kind_and_who() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let sam = person_now("sam");
        let kept = Delivery {
            item_id: "kept".into(),
            tree_id: "site".into(),
            kind: Default::default(),
            from_handle: "b-1".into(),
            from_agent_id: None,
            at_ms: now_ms(),
            name: "report.pdf".into(),
            size: 2_100_000,
            sha256: String::new(),
            note: "the margin numbers".into(),
            owner: Default::default(),
            pixels: None,
        };
        eng.db.save_delivery(&kept).unwrap();
        event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "kept", "name": "report.pdf", "size": 2_100_000 }));
        pin(&eng, "build");
        pin_written(&eng, "build", 2);
        let q = QuestionBox { question_id: "q-1".into(), prompt: "Which region ships first?".into(), options: vec!["Oslo".into(), "Lima".into()], queued: false, raised_at: now_ms(), dialog: None };
        state(&eng, "c-1", AgentState::WaitingQuestion(q.clone()));
        event(&eng, "c-1", EventKind::QuestionNeeded, "c-1 asks: Which region ships first?", serde_json::to_value(AgentState::WaitingQuestion(q)).unwrap());
        ask(&eng, &sam, Request::AnswerQuestion { tree_id: "site".into(), handle: "c-1".into(), question_id: "q-1".into(), answer: "Oslo".into() }).unwrap();
        event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 3 }));
        event(&eng, "b-1", EventKind::JobFinished, "nightly failed", serde_json::json!({ "job_id": "j-1", "name": "nightly", "status": "failed" }));
        let mut lead = eng.db.get_agent("site", "lead").unwrap();
        (lead.state, lead.wait_state, lead.last_message) = (AgentState::Idle, WaitState::WaitingForLead, Some("Merged the branch.".into()));
        eng.db.save_agent(&mut lead).unwrap();
        event(&eng, "lead", EventKind::AgentIdle, "idle", serde_json::Value::Null);
        let page = list(&eng, &sam, &[], false);
        let kinds: HashSet<ActivityKind> = page.items.iter().map(|i| i.kind).collect();
        assert_eq!(kinds.len(), 6, "a kind is missing from {:?}", page.items.iter().map(|i| &i.line).collect::<Vec<_>>());
        for item in &page.items {
            for word in item.line.split_whitespace() {
                let page = search(&eng, &sam, &format!("\"{word}\""), None).unwrap();
                assert!(found(&page).contains(&item.seq), "“{word}” didn't find “{}”", item.line);
            }
        }
        assert!(found(&search(&eng, &sam, "margin", None).unwrap()).contains(&page.items.iter().find(|i| i.kind == ActivityKind::File).unwrap().seq));
        let counted = match ask(
            &eng,
            &sam,
            Request::ActivityList { tree_id: "site".into(), kinds: Vec::new(), archived: false, before_seq: None, limit: 1, news_after: None, sort: None, skip: 0, counts: true },
        ) {
            Ok(ResponseData::Activity(page)) => page.counts.expect("no counts"),
            other => panic!("{other:?}"),
        };
        let mut said_kinds: Vec<(ActivityKind, u32)> = page.items.iter().fold(Vec::new(), |mut k, i| {
            match k.iter_mut().find(|(kind, _)| *kind == i.kind) {
                Some((_, n)) => *n += 1,
                None => k.push((i.kind, 1)),
            }
            k
        });
        let mut counted_kinds = counted.kinds.clone();
        said_kinds.sort_by_key(|(k, _)| format!("{k:?}"));
        counted_kinds.sort_by_key(|(k, _)| format!("{k:?}"));
        assert_eq!((counted.all as usize, counted_kinds, counted.archived), (page.items.len(), said_kinds, 0));
        let mut whos: std::collections::BTreeMap<String, u32> = Default::default();
        for i in &page.items {
            *whos.entry(i.by.clone().or(i.person.clone()).unwrap_or_default()).or_default() += 1;
        }
        assert_eq!(counted.by.into_iter().collect::<std::collections::BTreeMap<_, _>>(), whos);
        assert_eq!(found(&search(&eng, &sam, "by:sam kind:people", None).unwrap()).len() as u32, whos["sam"]);
        // (And the words a row cuts at 200 characters: a question's, an approval's.)
        let long = |last: &str| format!("{}{last}", "Compare the regions first. ".repeat(12));
        let q = AgentState::WaitingQuestion(QuestionBox { question_id: "q-2".into(), prompt: long("Reykjavik"), options: Vec::new(), queued: false, raised_at: now_ms(), dialog: None });
        let asked = event(&eng, "b-1", EventKind::QuestionNeeded, "b-1 asks: Compare the regions first.", serde_json::to_value(q).unwrap());
        let ap = serde_json::json!({ "kind": "waiting_approval", "approval_id": "ap-2", "summary": long("Montevideo"), "choices": [], "raw_box": "", "raised_at": now_ms() });
        assert!(matches!(serde_json::from_value(ap.clone()), Ok(AgentState::WaitingApproval(_))));
        let approval = event(&eng, "b-1", EventKind::ApprovalNeeded, "b-1 asks: Compare the regions first.", ap);
        assert_eq!(found(&search(&eng, &sam, "reykjavik", None).unwrap()), vec![asked]);
        assert_eq!(found(&search(&eng, &sam, "montevideo", None).unwrap()), vec![approval]);
        super::super::tests::ended(eng);
    }

    /// An older database's events are given the words a search reads after the daemon has
    /// started, newest first: a search meanwhile finds what has them and says how far the
    /// rest has come, a start after goes on from where the last stopped, and events a build
    /// from before wrote between two starts of this one are given theirs at the next.
    #[test]
    fn an_older_databases_words_are_stored_newest_first_and_gaps_after() {
        let (eng, dir) = test_engine();
        site(&eng);
        let kim = person("kim");
        let q =
            QuestionBox { question_id: "q-1".into(), prompt: format!("{}Reykjavik", "Compare the regions first. ".repeat(12)), options: Vec::new(), queued: false, raised_at: now_ms(), dialog: None };
        let asked = event(&eng, "b-1", EventKind::QuestionNeeded, "b-1 asks: Compare the regions first.", serde_json::to_value(AgentState::WaitingQuestion(q)).unwrap());
        let sent: Vec<u64> = (0..6).map(|n| event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": format!("f-{n}"), "name": format!("plan-{n}.txt"), "size": 3 }))).collect();
        // (As a build from before left it: no words, and nothing said of them.)
        eng.db.with_conn(|c| c.execute_batch("DROP TABLE activity_text; DELETE FROM daemon_meta WHERE key GLOB 'activity_text_*';").unwrap());
        let start = || ArmadaEngine::open_in(dir.join("state"), dir.join("armadad.sock"), dir.join("home"), "olo-agent-armada".into(), dir.join("run")).unwrap();
        let newest_first = |seqs: &[u64]| seqs.iter().rev().copied().collect::<Vec<_>>();
        let first = start();
        let page = search(&first, &kim, "plan", None).unwrap();
        let reading = page.found.and_then(|f| f.reading).expect("said read whole");
        assert_eq!((page.total, reading.read), (0, 0));
        // (A search that reads no words is whole at once.)
        for whole in ["kind:files", "kind:files when:today", "is:new kind:files"] {
            let page = search(&first, &kim, whole, None).unwrap();
            assert_eq!((found(&page), page.found.and_then(|f| f.reading)), (newest_first(&sent), None), "{whole}");
        }
        assert!(first.db.fill_activity_text_step(3).unwrap());
        assert_eq!(found(&search(&first, &kim, "plan", None).unwrap()), newest_first(&sent[3..]));
        super::super::tests::ended(first);
        let second = start();
        assert!(search(&second, &kim, "plan", None).unwrap().found.and_then(|f| f.reading).is_some_and(|r| r.read > 0), "begun again from nothing");
        while second.db.fill_activity_text_step(3).unwrap() {}
        let page = search(&second, &kim, "plan", None).unwrap();
        assert_eq!((found(&page), page.found.and_then(|f| f.reading)), (newest_first(&sent), None));
        // (Two more, as a build from before writes them: with no words.)
        let later: Vec<u64> =
            (6..8).map(|n| event(&second, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": format!("f-{n}"), "name": format!("plan-{n}.txt"), "size": 3 }))).collect();
        second.db.with_conn(|c| c.execute("DELETE FROM activity_text WHERE seq >= ?1", [later[0] as i64]).unwrap());
        super::super::tests::ended(second);
        let third = start();
        assert_eq!(found(&search(&third, &kim, "plan", None).unwrap()), newest_first(&sent));
        // (By the daemon's own thread, which tells the apps once, as it ends: a search on
        // screen that found part is asked again.)
        let pushes = third.subscribe_push();
        third.start_activity_read();
        let ended = pushes.recv_timeout(Duration::from_secs(75));
        assert!(matches!(ended, Ok(ServerPush::ActivityRead { read, of }) if read == of), "nothing told as the words were stored: {ended:?}");
        let all: Vec<u64> = sent.iter().chain(&later).copied().collect();
        assert_eq!(found(&search(&third, &kim, "plan", None).unwrap()), newest_first(&all));
        assert_eq!(found(&search(&third, &kim, "reykjavik", None).unwrap()), vec![asked]);
        // (No message is among these events. Looked at once its thread has let the engine go.)
        super::super::tests::until("the events not read for messages", 75, &|| third.db.messages_to_read().unwrap() == 0);
        for eng in [third, eng] {
            super::super::tests::ended(eng);
        }
        assert!(!pushes.try_iter().any(|p| matches!(p, ServerPush::ActivityRead { .. })), "told more than once");
    }

    /// `oa activity TREE show SEQ` says an item whole to whoever may see it, however far back:
    /// its row and its whole words and answer; to an agent, who answered without how the
    /// host knew them, and where the files a person's message carried are when they are in
    /// its own folder. One gone or not the asker's is said missing alike; more than 100 at
    /// once are refused.
    #[test]
    fn show_says_an_item_whole_to_whoever_may_see_it() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let sam = person_now("sam");
        // (Each by `oa`, which says its wire.)
        let agent = |handle: &str| CallerContext { wire: Some(olo_armada_proto::WIRE_LEVEL), ..agent_caller(&eng, "site", handle) };
        let (lead, b1, c1) = (agent("lead"), agent("b-1"), agent("c-1"));
        let q =
            QuestionBox { question_id: "q-show".into(), prompt: "Release the 4.2 build tonight?".into(), options: vec!["Yes".into(), "No".into()], queued: false, raised_at: now_ms(), dialog: None };
        state(&eng, "b-2", AgentState::WaitingQuestion(q.clone()));
        let asked = event(&eng, "b-2", EventKind::QuestionNeeded, "b-2 asks: Release the 4.2 build tonight?", serde_json::to_value(AgentState::WaitingQuestion(q)).unwrap());
        ask(&eng, &sam, Request::AnswerQuestion { tree_id: "site".into(), handle: "b-2".into(), question_id: "q-show".into(), answer: "Yes, after the smoke test".into() }).unwrap();
        let show = |caller: &CallerContext, seqs: Vec<u64>| match ask(&eng, caller, Request::ActivityShow { tree_id: "site".into(), seqs }) {
            Ok(ResponseData::ActivityShown(showing)) => showing,
            other => panic!("not shown: {other:?}"),
        };
        let to_sam = show(&sam, vec![asked, 9_999_999]);
        assert_eq!((to_sam.items.len(), to_sam.missing.clone()), (1, vec![9_999_999]));
        let item = &to_sam.items[0];
        assert_eq!((item.item.seq, item.item.state), (asked, ActivityState::Answered));
        let detail = item.detail.clone().expect("no detail");
        assert_eq!((detail.body.as_str(), detail.answer), ("Release the 4.2 build tonight?", Some(DetailAnswer::Text { text: "Yes, after the smoke test".into() })));
        assert_eq!(detail.answered_by, Some(DetailAnsweredBy::Person { name: "sam".into(), known_by: Some(KnownBy::OwnKey) }));
        assert_eq!(item.item.answered_by.as_ref().and_then(|a| a.known_by), Some(KnownBy::OwnKey));
        for agent in [&lead, &b1] {
            let shown = show(agent, vec![asked]);
            let item = &shown.items[0];
            assert_eq!(item.detail.as_ref().and_then(|d| d.answered_by.clone()), Some(DetailAnsweredBy::Person { name: "sam".into(), known_by: None }));
            assert_eq!(item.item.answered_by.as_ref().map(|a| (a.name.as_str(), a.known_by)), Some(("sam", None)));
        }
        let to_c1 = show(&c1, vec![asked]);
        assert_eq!((to_c1.items.len(), to_c1.missing), (0, vec![asked]));
        assert!(ask(&eng, &sam, Request::ActivityShow { tree_id: "site".into(), seqs: (1..=101).collect() }).unwrap_err().contains("too_many"));
        // (A pin's changes written as one event, by b-1 and by several, and changed since: each
        // says its own.)
        pin(&eng, "build");
        let b1_id = eng.db.get_agent("site", "b-1").unwrap().agent_id;
        let written = |count: u32, others: bool| {
            let payload = serde_json::json!({ "name": "build", "title": "build", "count": count, "first_ms": now_ms(), "by_others_too": others });
            eng.db.append_event("site", Some(&b1_id), Some("b-1"), EventKind::PinChanged, "changed", payload, None).unwrap().seq
        };
        let (three, mixed) = (written(3, false), written(2, true));
        written(1, false);
        let line = |seq: u64| show(&sam, vec![seq]).items.remove(0).item.line;
        assert_eq!((line(three), line(mixed)), ("b-1 changed the pin “build” 3 times".to_owned(), "The pin “build” was changed 2 times, last by b-1".to_owned()));
        // (Two turns of the lead ended with no words kept: the one it waits on now says its
        // last message; the earlier doesn't, nor either once it works again.)
        let mut waits = eng.db.get_agent("site", "lead").unwrap();
        (waits.state, waits.wait_state, waits.last_message) = (AgentState::Idle, WaitState::WaitingForLead, Some("Merged the branch.".into()));
        eng.db.save_agent(&mut waits).unwrap();
        let turns: Vec<u64> = (0..2).map(|_| event(&eng, "lead", EventKind::AgentIdle, "idle", serde_json::Value::Null)).collect();
        let bodies = || turns.iter().map(|seq| show(&sam, vec![*seq]).items[0].detail.as_ref().map(|d| d.body.clone()).unwrap_or_default()).collect::<Vec<_>>();
        assert_eq!(bodies(), ["", "Merged the branch."]);
        waits.state = AgentState::Working;
        eng.db.save_agent(&mut waits).unwrap();
        assert_eq!(bodies(), ["", ""]);
        // (A person's message with a file to d-1, a harness's agent below b-1: d-1 is told
        // where the file is, b-1 isn't.)
        let mut d1 = AgentManifest::minimal("site", "d-1", CliKind::Claude, "/srv/site");
        d1.parent_handle = Some("b-1".into());
        assert!(eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request: Request::AgentUpsert { manifest: d1, start_now: false } }).ok);
        let d1 = agent("d-1");
        let d1_id = eng.db.get_agent("site", "d-1").unwrap().agent_id;
        let folder = super::super::files::files_dir_in(&eng.state_dir, &d1_id);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("plan.txt"), "steps").unwrap();
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: "sam".into(), auth_level: AuthLevel::VerifiedKey { fingerprint: "SHA256:sam".into() } };
        let sent = ask(
            &eng,
            &sam,
            Request::Send {
                selector: TargetSelector { tree_id: "site".into(), handles: vec!["d-1".into()], ..Default::default() },
                text: "Here is the plan.".into(),
                envelope: MessageEnvelope::Human { user, place: None },
                pin: false,
                place: None,
                about: None,
                files: vec!["plan.txt".into()],
                reply_to: None,
            },
        );
        assert!(sent.is_ok(), "{sent:?}");
        let message = list(&eng, &sam, &[ActivityKind::People], false).items.into_iter().find(|i| i.line.contains("d-1")).expect("no item for the message").seq;
        let to_d1 = show(&d1, vec![message]);
        assert_eq!(to_d1.items[0].files_in.as_deref(), Some(folder.to_str().unwrap()));
        assert_eq!(show(&b1, vec![message]).items[0].files_in, None);
        super::super::tests::ended(eng);
    }

    /// A search by what is new finds what its asker still draws new: what the person hasn't
    /// seen, what they keep unread, and the rows the app marked seen as they looked and draws
    /// new till the tab is left (`fresh`), what other people did among them. `is:seen` and
    /// `-is:new` find the rest. What is archived is never new; another project's row given as
    /// `fresh` finds nothing; and more of them than a mark takes are refused. (Fault it
    /// catches: the app marks what it lists seen as the tab opens, so `is:new`, typed a moment
    /// later, found none of the rows drawn new.)
    #[test]
    fn a_search_by_new_finds_what_its_asker_still_draws_new() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let kim = person_now("kim");
        let file = |id: &str| event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": id, "name": format!("{id}.txt"), "size": 3 }));
        let old = file("f-1");
        let sent = file("f-2");
        let stop = event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        ask(&eng, &person_now("sam"), Request::BoardAdd { tree_id: "site".into(), section: BoardSection::Doing, text: "deploy".into(), owner: None }).unwrap();
        let did = list(&eng, &kim, &[ActivityKind::People], false).items[0].seq;
        let kept = file("f-3");
        let later = file("f-4");
        let elsewhere = eng.db.append_event("elsewhere", None, Some("b-9"), EventKind::AgentExited, "b-9 exited with code 1", serde_json::json!({ "code": 1 }), None).unwrap().seq;
        let mark = |seqs: Vec<u64>, seen: Option<bool>, archived: Option<bool>, unread: Option<bool>| {
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs, seen, archived, unread, counted_to: None }).unwrap();
        };
        mark(vec![kept], Some(false), None, Some(true));
        // (The app, as the person looks.)
        mark(vec![old, sent, stop, did, kept], Some(true), None, None);
        let by = |text: &str, fresh: &[u64]| {
            let find = ActivityFind::parse(text, now_ms(), |_| 0).unwrap();
            let fresh = fresh.to_vec();
            let request =
                Request::ActivitySearch { tree_id: "site".into(), find, kinds: Vec::new(), archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false, fresh };
            match ask(&eng, &kim, request) {
                Ok(ResponseData::Activity(page)) => Ok(found(&page).into_iter().filter(|seq| *seq >= old).collect::<Vec<_>>()),
                Ok(other) => panic!("no page: {other:?}"),
                Err(why) => Err(why),
            }
        };
        let fresh = [sent, stop, did, elsewhere];
        assert_eq!(by("is:new", &fresh).unwrap(), vec![later, kept, did, stop, sent]);
        assert_eq!(by("is:seen", &fresh).unwrap(), vec![old]);
        assert_eq!(by("-is:new", &fresh).unwrap(), vec![old]);
        assert_eq!(by("-is:seen", &fresh).unwrap(), vec![later, kept, did, stop, sent]);
        assert_eq!(by("is:new", &[]).unwrap(), vec![later, kept], "by the person's marks alone, as `oa` asks");
        // (Archived, seen or not: never new, as the list's own count has it.)
        mark(vec![sent, later], None, Some(true), None);
        assert_eq!(by("kind:archived is:new", &fresh).unwrap(), Vec::<u64>::new());
        assert_eq!(by("kind:archived is:seen", &fresh).unwrap(), vec![later, sent]);
        let many: Vec<u64> = (1..=FIND_MOST as u64 + 1).collect();
        assert!(by("is:new", &many).unwrap_err().contains("too_many"));
        assert!(by("is:new", &many[1..]).is_ok());
        super::super::tests::ended(eng);
    }

    /// An item a person keeps unread stays new for them, however the app marks what they
    /// look at, across lists and starts, till they mark it read, or archive it; and it is
    /// counted. What people did takes no such mark, and a seen mark an older build puts on
    /// one says it is read.
    #[test]
    fn an_item_kept_unread_stays_new_till_read_or_archived() {
        let (eng, _dir) = test_engine();
        site(&eng);
        let kim = person_now("kim");
        let file = event(&eng, "b-1", EventKind::FileSent, "sent", serde_json::json!({ "item_id": "f-1", "name": "a.txt", "size": 3 }));
        let stop = event(&eng, "b-2", EventKind::AgentExited, "exited", serde_json::json!({ "code": 1 }));
        let mark = |seqs: Vec<u64>, seen: Option<bool>, archived: Option<bool>, unread: Option<bool>| {
            ask(&eng, &kim, Request::ActivityMark { tree_id: "site".into(), seqs, seen, archived, unread, counted_to: None }).unwrap();
        };
        let row = |seq: u64, archived: bool| {
            let page = list(&eng, &kim, &[], archived);
            let i = page.items.iter().find(|i| i.seq == seq).unwrap_or_else(|| panic!("{seq} not listed"));
            (i.seen, i.kept_unread, page.unseen)
        };
        mark(vec![file, stop], Some(true), None, None);
        assert_eq!(row(file, false), (true, false, 0));
        // (Mark as Unread; then the app marks what the person looks at seen, as it does.)
        mark(vec![file], Some(false), None, Some(true));
        mark(vec![file, stop], Some(true), None, None);
        assert_eq!(row(file, false), (false, true, 1));
        // (Mark as Read.)
        mark(vec![file], Some(true), None, Some(false));
        assert_eq!(row(file, false), (true, false, 0));
        // (Unread again, then archived: kept unread no longer.)
        mark(vec![file], Some(false), None, Some(true));
        mark(vec![file], None, Some(true), None);
        assert_eq!(row(file, true), (true, false, 0));
        // (And back from the archive, read; as when unseen is asked with the archive.)
        mark(vec![file], None, Some(false), None);
        assert_eq!(row(file, false), (true, false, 0));
        mark(vec![file], Some(false), Some(true), Some(true));
        assert_eq!(row(file, true), (true, false, 0));
        mark(vec![file], None, Some(false), None);
        assert_eq!(row(file, false), (true, false, 0));
        mark(vec![file], None, Some(true), None);
        // (Unread asked of it once it is archived, as by one who hadn't seen it go: seen
        // still, there and brought back. Asked as it is brought back, it is kept unread.)
        mark(vec![file], Some(false), None, Some(true));
        assert_eq!(row(file, true), (true, false, 0));
        mark(vec![file], None, Some(false), None);
        assert_eq!(row(file, false), (true, false, 0));
        mark(vec![file], None, Some(true), None);
        mark(vec![file], Some(false), Some(false), Some(true));
        assert_eq!(row(file, false), (false, true, 1));
        mark(vec![file], None, Some(true), None);
        // (What people did: no such mark.)
        ask(&eng, &kim, Request::BoardAdd { tree_id: "site".into(), section: BoardSection::Doing, text: "deploy".into(), owner: None }).unwrap();
        let did = list(&eng, &kim, &[ActivityKind::People], false).items[0].seq;
        mark(vec![did], Some(false), None, Some(true));
        mark(vec![did], Some(true), None, None);
        assert_eq!(row(did, false), (true, false, 0));
        // (An older build marks it seen: read.)
        mark(vec![stop], Some(false), None, Some(true));
        assert_eq!(row(stop, false), (false, true, 1));
        eng.db.with_conn(|c| c.execute("UPDATE activity_marks SET seen_at = 1 WHERE seq = ?1", [stop as i64]).unwrap());
        assert_eq!(row(stop, false), (true, false, 0));
        super::super::tests::ended(eng);
    }
}
