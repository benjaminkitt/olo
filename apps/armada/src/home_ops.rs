//! Changes a person makes to a host's home in a File Manager (#169): copies, moves,
//! duplicates, names, the Trash and Undo; and the host's items made on this computer where
//! another app claims them (a drag or a paste out of a File Manager, a promise).
//!
//! Each change runs on the host, one at a time for each host, on a worker of the host's own
//! (as uploads do), so none waits silent in the host's queue. Its progress shows in its File
//! Manager's one row, the uploads' ([`ArmadaApp::op_progress`]), where it takes a moment;
//! its names taken are asked with the uploads' alert; its end, where something is to say, in
//! the status line. Undo keeps a [`History`] for each host: a step is what to take back, a
//! list each of items placed, made and trashed ([`Change`]), and what of it couldn't be is
//! there to undo again.
//!
//! Everything here is of one connection ([`Scope`]). Once the person disconnects a host or
//! edits its address, what waited for it is stopped and its Undo is gone, so nothing asked
//! of one computer is ever done on another. Its uploads, its Find and Get Info windows and
//! its Quick Look end with it too.
//!
//! A Cut is held by one paste at a time ([`CutHeld`] in a File Manager, [`Held`] where
//! another app claimed it): used up once anything of it has gone from where it was, or may
//! have, and there to paste again otherwise.
//!
//! [`History`]: olo_kit::undo::History

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use olo_armada_proto::files::home_upload::Choice;
use olo_armada_proto::folders::{FolderAsk as Ask, MAX_ASK, Placed, Source, Stopped, TransferOp, TrashReceipt, Trashed};
use olo_files::progress::{CancelWake, Progress};
use olo_folder_view::JobKind;
use olo_folder_view::folder::FolderMsg;
use olo_kit::undo::Purpose;
use olo_kit::widgets::{Alert, Button, StatusBar, StringView};
use olo_kit::{Cx, Element, InteractiveElement as _, IntoElement as _, LocalWindow, Messenger, ParentElement as _, Styled as _, div, px};
use olo_kit_base::files::format_size;
use olo_kit_base::metrics as m;
use olo_kit_base::promise::Held;
use olo_kit_base::tracker::{RemoteScheme, RexPath};

use crate::file_manager::calls::{self, Ended, Going};
use crate::file_manager::{CutHeld, Paste, Scope, paste_of};
use crate::home_download::{Download, LetGo};
use crate::{ArmadaApp, Msg};

static NEXT: AtomicU64 = AtomicU64::new(1);

/// How long a change runs before its row shows: most have ended by then, and a row that
/// comes and goes says nothing.
const SHOWN_AFTER: Duration = Duration::from_millis(250);

/// Said of items that aren't in a host's home.
const NOT_CHANGED_HERE: &str = "Only items in the home folder can be changed here.";
pub(crate) const NOT_COPIED_HERE: &str = "Only items in the home folder can be copied.";

/// What a change does on its host.
#[derive(Clone, Debug)]
pub(crate) enum Act {
    /// Items copied, moved or duplicated into a folder (from home).
    Transfer(TransferOp, Vec<Source>, String),
    Trash(Vec<Source>),
    Restore(Vec<Source>),
    /// These items of the Trash removed for good: those the person was asked about.
    EmptyTrash(InTrash),
    /// A step of Undo's (or Redo's) taken back.
    TakeBack(Change),
    Rename(Source, String),
    /// Items of the host (from home) made in a folder of this computer's; `cut`: then put
    /// in the host's Trash.
    Download {
        items: Vec<Source>,
        dest: PathBuf,
        cut: bool,
    },
}

/// What Undo (or Redo) takes back: items made by a copy, a new folder or a restore (each put
/// in the Trash), items placed by a move or a rename (each moved back), and items put in the
/// Trash (each put back). Each frees what the next needs ([`Work::take_back`]): what a move
/// replaced is put back once the item moved has gone from there, and is in the way of it again
/// when that is done again.
#[derive(Clone, Debug, Default)]
pub(crate) struct Change {
    placed: Vec<Placed>,
    made: Vec<Source>,
    trashed: Vec<TrashReceipt>,
}

impl Change {
    fn is_empty(&self) -> bool {
        self.placed.is_empty() && self.made.is_empty() && self.trashed.is_empty()
    }
}

/// Why a change runs: done by the person (named so for Undo), or an Undo or a Redo of a
/// step of that name.
#[derive(Clone, Debug)]
enum Why {
    Do(&'static str),
    Undo(String),
    Redo(String),
    /// Nothing to take back (Empty Trash, a download).
    Plain,
}

/// What the worker tells the window.
#[derive(Clone)]
pub(crate) enum Told {
    /// A promise claimed, and the app that claimed it heard so.
    Go(Arc<Pasted>),
    Started(u64),
    /// It has run for [`SHOWN_AFTER`].
    Slow(u64),
    Working(u64, Working),
    /// A Cut's copies are in place: so many of its originals, of so many, are in the host's
    /// Trash.
    LettingGo(u64, u64, u64),
    Conflict(u64, Vec<String>, bool),
    Choice(u64, Choice),
    Done(u64, Box<Outcome>),
    Stop(u64),
}

/// A download another app asked for by a promise.
pub(crate) struct Pasted {
    scope: Scope,
    items: Vec<Source>,
    dest: PathBuf,
    cut: bool,
    /// Its items, as a sentence names them.
    names: String,
    /// The promise's token, taken once.
    held: Mutex<Option<Held>>,
}

/// What of a host's Trash Empty Trash was asked of: what was in it as the question was put,
/// and what the person had already asked to be put there. What comes to it later stays, also
/// an item of these put back and trashed again.
#[derive(Clone, Debug)]
pub(crate) struct InTrash {
    items: Vec<Trashed>,
    /// What each change asked of the host before put there: it has ended by the time these
    /// are removed.
    coming: Vec<Receipts>,
    /// Their number is known: nothing asked of the host before may change it.
    counted: bool,
}

impl InTrash {
    /// The items asked about, by now.
    fn named(&self) -> Vec<Trashed> {
        let mut items = self.items.clone();
        let seen: HashSet<&Trashed> = self.items.iter().collect();
        for receipts in &self.coming {
            let receipts = receipts.lock().unwrap_or_else(|e| e.into_inner());
            items.extend(receipts.iter().map(TrashReceipt::trashed).filter(|item| !seen.contains(item)));
        }
        items
    }
}

/// What a change put in the host's Trash, once it has ended.
type Receipts = Arc<Mutex<Vec<TrashReceipt>>>;

/// How many of `items`, from the first, one ask of Empty Trash has room to name.
fn emptied_at_once(items: &[Trashed]) -> usize {
    let limit = MAX_ASK;
    #[cfg(test)]
    let limit = tests::batch_limit(limit, tests::TRASH_BYTES);
    let mut room = limit - 1024;
    let fits = |item: &&Trashed| {
        let left = serde_json::to_vec(item).ok().and_then(|json| room.checked_sub(json.len() + 1));
        room = left.unwrap_or(0);
        left.is_some()
    };
    items.iter().take_while(fits).count()
}

#[derive(Clone, Default)]
pub(crate) struct Working {
    files: u64,
    bytes: u64,
    total_files: Option<u64>,
    total_bytes: Option<u64>,
}

/// How a change ended: what Undo takes back of it, what it placed (selected where they
/// are shown), and what to say.
#[derive(Clone, Default)]
pub(crate) struct Outcome {
    change: Change,
    /// What of a step to take back wasn't, there to undo (or redo) again.
    left: Change,
    /// What is no longer in the Trash, for good.
    emptied: Vec<Trashed>,
    placed: Vec<String>,
    /// Said in the status line: an error, or why it stopped partway.
    failed: Option<String>,
    said: Option<String>,
    /// `said` is of something that went wrong.
    said_failed: bool,
    /// A download's items that didn't come (none: all came).
    missed: Option<Missed>,
    /// The names of a Cut's originals in the host's Trash that are newer than their copies,
    /// and what is said of them on the desktop too: emptying it would delete the newest there
    /// is, and the status line doesn't stay.
    newer: Option<(String, String)>,
    /// The host refused the name typed for an item: taken, or no name at all.
    name_refused: bool,
    /// The person stopped it.
    stopped: bool,
    /// The connection ended: what it did isn't known.
    lost: bool,
}

/// A download's items that didn't come, said on the desktop.
#[derive(Clone)]
struct Missed {
    /// The first of them, and how many more.
    names: String,
    why: String,
    /// They are missing for one reason, which `said` is and doesn't name them: these are
    /// their names as the status line has them.
    one_reason: Option<String>,
}

/// The stop, the wake and the answer a change's worker and the window share.
#[derive(Default)]
struct Gate {
    stop: AtomicBool,
    wake: CancelWake,
    choice: Mutex<Option<Choice>>,
    answered: Condvar,
    /// A download's stream, shut by Stop so a read waiting ends at once.
    stream: Mutex<Option<UnixStream>>,
}

impl Gate {
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake.wake();
        if let Some(stream) = self.stream.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        // (Under the lock a wait begins with: a worker that saw no stop yet is waiting by
        // now, and hears this.)
        let _choice = self.choice.lock().unwrap_or_else(|e| e.into_inner());
        self.answered.notify_all();
    }

    fn choose(&self, choice: Choice) {
        *self.choice.lock().unwrap_or_else(|e| e.into_inner()) = Some(choice);
        self.answered.notify_all();
    }

    fn wait_choice(&self) -> Choice {
        let mut choice = self.choice.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Choice::Stop;
            }
            if let Some(c) = choice.take() {
                return c;
            }
            choice = self.answered.wait(choice).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// What a change's row says it is doing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Doing {
    Copy,
    Move,
    Duplicate,
    Download,
    Empty,
    Trash,
    /// A name, Undo, Restore.
    Other,
}

impl Doing {
    fn of(act: &Act) -> Doing {
        match act {
            Act::Transfer(TransferOp::Copy, ..) => Doing::Copy,
            Act::Transfer(TransferOp::Move, ..) => Doing::Move,
            Act::Transfer(TransferOp::Duplicate, ..) => Doing::Duplicate,
            Act::Download { .. } => Doing::Download,
            Act::EmptyTrash(_) => Doing::Empty,
            Act::Trash(..) => Doing::Trash,
            _ => Doing::Other,
        }
    }

    fn working(self) -> &'static str {
        match self {
            Doing::Copy => "Copying",
            Doing::Move => "Moving",
            Doing::Duplicate => "Duplicating",
            Doing::Download => "Downloading",
            Doing::Empty => "Emptying the Trash",
            Doing::Trash | Doing::Other => "Changing Files",
        }
    }

    fn queued(self) -> &'static str {
        match self {
            Doing::Copy => "Copy Queued",
            Doing::Move => "Move Queued",
            Doing::Duplicate => "Duplicate Queued",
            Doing::Download => "Download Queued",
            Doing::Empty => "Empty Trash Queued",
            Doing::Trash | Doing::Other => "Change Queued",
        }
    }

    /// The conflict alert's title, naming the act.
    fn conflicts(self) -> &'static str {
        match self {
            Doing::Move => "Move Name Conflicts",
            Doing::Download => "Download Name Conflicts",
            _ => "Copy Name Conflicts",
        }
    }
}

#[derive(Clone)]
enum Phase {
    Queued,
    Working(Working),
    Conflict,
    Stopping,
}

/// A change of a File Manager's, as the window shows it.
pub(crate) struct Op {
    id: u64,
    /// The File Manager it shows in.
    win: u64,
    scope: Scope,
    doing: Doing,
    /// How many items it was asked of, where that is how far it can go (the Trash).
    count: Option<u64>,
    gate: Arc<Gate>,
    phase: Phase,
    /// Its row has been up, or it has run long enough for one ([`SHOWN_AFTER`]).
    shown: bool,
    alert: Option<LocalWindow<Alert>>,
    why: Why,
    /// A download's: the host's name, and its items' names (said where it fails).
    download: Option<(Option<String>, String)>,
    /// Edit Name's: the item, and the name typed for it.
    rename: Option<(PathBuf, String)>,
    /// What it puts in the Trash, where that is what it is for.
    trashing: Option<Receipts>,
    /// A Cut's pasted on its own host: no other paste has it meanwhile.
    cut: Option<CutHeld>,
    /// A Cut's that another app pasted: no other claim has it meanwhile.
    promise: Option<Held>,
}

impl Op {
    fn shows(&self) -> bool {
        self.shown || !matches!(self.phase, Phase::Working(_))
    }

    /// Begun, or going on after the person's answer: nothing said of how far yet.
    fn begun(&self) -> Phase {
        Phase::Working(Working { total_files: self.count, ..Working::default() })
    }
}

impl Drop for Op {
    fn drop(&mut self) {
        self.gate.stop();
    }
}

struct Work {
    id: u64,
    scope: Scope,
    act: Act,
    gate: Arc<Gate>,
    to: Messenger<Msg>,
    /// Where a download is recorded while it runs (`AppFiles::downloads`).
    downloads: PathBuf,
    /// The host is this computer.
    here: bool,
    /// [`Op::trashing`].
    trashing: Option<Receipts>,
    /// A download's: the app isn't replaced by a new version till it has ended.
    _downloading: Option<Downloading>,
}

/// How many downloads run or wait to.
static DOWNLOADING: AtomicUsize = AtomicUsize::new(0);

/// A download under way: an upgrade of the app waits while there is one ([`downloading`]),
/// since the new version would begin without it.
struct Downloading;

impl Downloading {
    fn begin() -> Downloading {
        DOWNLOADING.fetch_add(1, Ordering::AcqRel);
        Downloading
    }
}

impl Drop for Downloading {
    fn drop(&mut self) {
        if DOWNLOADING.fetch_sub(1, Ordering::AcqRel) == 1 {
            olo_kit::upgrade_may_be_free();
        }
    }
}

/// Whether a host's files are being downloaded.
pub(crate) fn downloading() -> bool {
    DOWNLOADING.load(Ordering::Acquire) > 0
}

impl Work {
    fn tell(&self, told: Told) {
        self.to.send(Msg::HomeOp(told));
    }

    /// The step it was to take back, none of which is.
    fn step(&self) -> Change {
        match &self.act {
            Act::TakeBack(change) => change.clone(),
            _ => Change::default(),
        }
    }

    fn stopped(&self) -> bool {
        self.gate.stop.load(Ordering::Acquire)
    }

    fn run(self) {
        if self.stopped() {
            return self.ended(Outcome { stopped: true, left: self.step(), ..Outcome::default() });
        }
        self.tell(Told::Started(self.id));
        let outcome = match &self.act {
            Act::Download { items, dest, cut } => self.download(items, dest, *cut),
            Act::TakeBack(change) => self.take_back(change),
            Act::EmptyTrash(asked) => self.empty(&asked.named()),
            act => outcome_of(act, self.change(act.clone())),
        };
        if let Some(receipts) = &self.trashing {
            receipts.lock().unwrap_or_else(|e| e.into_inner()).clone_from(&outcome.change.trashed);
        }
        self.ended(outcome);
    }

    fn ended(&self, outcome: Outcome) {
        self.tell(Told::Done(self.id, Box::new(outcome)));
    }

    /// Items of the host's Trash removed for good, as many at a time as an ask has room for:
    /// where one can't be, the rest are all the same, and why is said after them. An item with no
    /// record is known by when it last changed, which the removal of another of its names
    /// changes: it is asked for as the host then says.
    fn empty(&self, items: &[Trashed]) -> Outcome {
        let (mut asked, mut done, mut files) = (items.to_vec(), 0, 0);
        let (mut emptied, mut refused) = (Vec::new(), None);
        loop {
            let rest = &asked[done..];
            let some = emptied_at_once(rest).max(1).min(rest.len());
            let act = Act::EmptyTrash(InTrash { items: rest[..some].to_vec(), coming: Vec::new(), counted: true });
            let ended = self.change_after((some < items.len()).then_some(files), act.clone());
            let mut now = HashMap::new();
            if let Ended::Done { removed, relinked, .. } = &ended {
                files += removed;
                now.extend(relinked.iter().map(|link| ((link.ident, link.was_ns), link.at_ns)));
            }
            let to_its_end = matches!(ended, Ended::Done { .. });
            let mut out = outcome_of(&act, ended);
            if to_its_end && !out.stopped {
                // (Which of them the host couldn't remove it doesn't say.)
                if out.failed.is_none() {
                    emptied.extend_from_slice(&items[done..done + some]);
                }
                done += some;
            }
            if !out.lost {
                refused = refused.or(out.failed.take());
                out.failed.clone_from(&refused);
            }
            if !to_its_end || out.stopped || done == items.len() {
                return Outcome { emptied, ..out };
            }
            for item in &mut asked[done..] {
                if let Some(visit) = item.visit.as_mut().filter(|visit| visit.record.is_none()) {
                    visit.at_ns = now.get(&(item.ident, visit.at_ns)).copied().unwrap_or(visit.at_ns);
                }
            }
        }
    }

    /// One ask of the host's, run to its end.
    fn change(&self, act: Act) -> Ended {
        self.change_after(None, act)
    }

    /// [`Work::change`], of a change asked in parts where those before it did so many files:
    /// how many there are in all isn't known then.
    fn change_after(&self, before: Option<u64>, act: Act) -> Ended {
        let (id, gate) = (self.id, self.gate.clone());
        let mut told = Instant::now() - Duration::from_secs(1);
        calls::change(
            &self.scope,
            |id| ask_of(id, act),
            &self.gate.stop,
            &self.gate.wake,
            |going| match going {
                Going::Working { files, bytes, total_files, total_bytes } => {
                    // (At most ten a second: the host says four.)
                    if told.elapsed() >= Duration::from_millis(100) {
                        told = Instant::now();
                        let working = Working { files, bytes, total_files, total_bytes };
                        self.tell(Told::Working(id, before.map_or(working, |before| Working { files: before + files, ..Working::default() })));
                    }
                    Choice::Skip
                }
                Going::Conflicts(names) => {
                    let cannot_replace = names.iter().any(|c| !c.replaceable);
                    self.tell(Told::Conflict(id, names.into_iter().map(|c| c.name).collect(), cannot_replace));
                    gate.wait_choice()
                }
            },
        )
    }

    /// A step taken back: what it made put in the Trash, what it placed moved back, what it
    /// trashed put back. What that did is the step to take back next, and what of it wasn't
    /// done is left as it was. What has the name an item goes back to makes way only as that
    /// one goes, and is there again where it didn't; and what an item took the place of is
    /// back as soon as that one has gone from there, though another can't go: a step half done
    /// has lost nothing.
    fn take_back(&self, change: &Change) -> Outcome {
        let mut out = Outcome { left: change.clone(), ..Outcome::default() };
        let goes_to: HashSet<&str> = change.placed.iter().map(|p| p.from.as_str()).chain(change.trashed.iter().map(|r| r.origin.as_str())).collect();
        let (ways, made): (Vec<Source>, Vec<Source>) = change.made.iter().cloned().partition(|m| goes_to.contains(m.path.as_str()));
        let mut failed = if made.is_empty() { None } else { self.trash_made(made, &mut out) };
        let mut ways: HashMap<String, Source> = ways.into_iter().map(|m| (m.path.clone(), m)).collect();
        let mut trashed = change.trashed.clone();
        // (In the order they are kept, together where nothing makes way between them.)
        let mut runs: Vec<(Option<Source>, Vec<Placed>)> = Vec::new();
        for placed in &change.placed {
            match (ways.remove(&placed.from), runs.last_mut()) {
                (None, Some((None, run))) => run.push(placed.clone()),
                (way, _) => runs.push((way, vec![placed.clone()])),
            }
        }
        let (mut skipped, mut stayed) = (Vec::new(), None);
        for (way, items) in runs {
            if failed.is_some() || self.stopped() {
                break;
            }
            if let Some(way) = &way {
                failed = self.trash_made(vec![way.clone()], &mut out);
                if !out.change.trashed.iter().any(|receipt| receipt.origin == way.path) {
                    break;
                }
            }
            match self.change(Act::TakeBack(Change { placed: items, ..Change::default() })) {
                Ended::Done { placed, skipped: passed, left, stopped, .. } => {
                    let back: HashSet<(&str, &str)> = placed.iter().map(|now| (now.to.as_str(), now.from.as_str())).collect();
                    out.left.placed.retain(|was| !back.contains(&(was.from.as_str(), was.to.as_str())));
                    out.placed.extend(placed.iter().map(|p| p.to.clone()));
                    let freed: HashSet<&str> = placed.iter().map(|now| now.from.as_str()).collect();
                    let theirs = trashed.extract_if(.., |receipt| freed.contains(receipt.origin.as_str())).collect();
                    let not_back = self.put_back(theirs, true, &mut out);
                    if placed.is_empty() {
                        self.give_back(way.into_iter().collect(), &mut out);
                    }
                    out.change.placed.extend(placed);
                    skipped.extend(passed);
                    stayed = stayed.or(left);
                    failed = refusal(stopped).or(not_back);
                }
                Ended::Refused(_, why) => {
                    self.give_back(way.into_iter().collect(), &mut out);
                    failed = Some(why);
                }
                Ended::Lost(why) => failed = Some(why),
                _ => {}
            }
        }
        out.said = left_where_it_was(if self.stopped() { &[] } else { &skipped }, stayed.as_deref());
        if failed.is_none() && !self.stopped() {
            // (An item that didn't go keeps the place of what it replaced.)
            let kept: HashSet<&str> = out.left.placed.iter().map(|p| p.to.as_str()).collect();
            trashed.retain(|receipt| !kept.contains(receipt.origin.as_str()));
            if !ways.is_empty() {
                failed = self.trash_made(ways.values().cloned().collect(), &mut out);
                let went: HashSet<&str> = out.change.trashed.iter().map(|receipt| receipt.origin.as_str()).collect();
                trashed.retain(|receipt| went.contains(receipt.origin.as_str()) || !ways.contains_key(&receipt.origin));
            }
            if !self.stopped() {
                failed = failed.or(self.put_back(trashed, false, &mut out));
            }
            let came: HashSet<&str> = out.change.made.iter().map(|item| item.path.as_str()).collect();
            let alone = ways.into_values().filter(|way| !came.contains(way.path.as_str())).collect();
            self.give_back(alone, &mut out);
        }
        out.stopped = self.stopped() && !out.left.is_empty();
        out.failed = failed;
        out
    }

    /// Items put back from the Trash where they were, each though another can't be
    /// (`to_the_end`: Stop or not): why the first of those couldn't, if so. One that isn't in
    /// the Trash any more never can be, so it is no part of what is left to take back.
    fn put_back(&self, trashed: Vec<TrashReceipt>, to_the_end: bool, out: &mut Outcome) -> Option<String> {
        if trashed.is_empty() {
            return None;
        }
        let back = Act::TakeBack(Change { trashed: trashed.clone(), ..Change::default() });
        match if to_the_end { self.to_the_end(back) } else { self.change(back) } {
            Ended::Done { placed, stopped, gone, .. } => {
                let there: HashSet<&str> = placed.iter().map(|now| now.to.as_str()).collect();
                let gone: HashSet<Trashed> = gone.iter().filter_map(|&at| trashed.get(at as usize)).map(TrashReceipt::trashed).collect();
                out.left.trashed.retain(|receipt| !there.contains(receipt.origin.as_str()) && !gone.contains(&receipt.trashed()));
                out.placed.extend(placed.iter().map(|p| p.to.clone()));
                out.change.made.extend(placed.into_iter().map(|p| Source { path: p.to, ident: p.ident }));
                refusal(stopped)
            }
            Ended::Refused(_, why) | Ended::Lost(why) => Some(why),
            _ => None,
        }
    }

    /// One ask of the host's, run to its end though the person says Stop: what is half done
    /// without it.
    fn to_the_end(&self, act: Act) -> Ended {
        calls::change(&self.scope, |id| ask_of(id, act), &AtomicBool::new(false), &CancelWake::new(), |_| Choice::Skip)
    }

    /// Items a step made put in the Trash: why not all of them, if so.
    fn trash_made(&self, made: Vec<Source>, out: &mut Outcome) -> Option<String> {
        match self.change(Act::Trash(made)) {
            Ended::Trashed { receipts, stopped } => {
                let went: HashSet<&str> = receipts.iter().map(|r| r.origin.as_str()).collect();
                out.left.made.retain(|made| !went.contains(made.path.as_str()));
                out.change.trashed.extend(receipts);
                refusal(stopped)
            }
            Ended::Refused(_, why) | Ended::Lost(why) => Some(why),
            _ => None,
        }
    }

    /// `ways`, put in the Trash to make way for items that didn't come, put back where they
    /// were.
    fn give_back(&self, ways: Vec<Source>, out: &mut Outcome) {
        let mut ways: HashMap<String, Source> = ways.into_iter().map(|way| (way.path.clone(), way)).collect();
        let trashed: Vec<TrashReceipt> = out.change.trashed.iter().filter(|receipt| ways.contains_key(&receipt.origin)).cloned().collect();
        if trashed.is_empty() {
            return;
        }
        if let Ended::Done { placed, .. } = self.to_the_end(Act::TakeBack(Change { trashed, ..Change::default() })) {
            let there: HashSet<&str> = placed.iter().map(|now| now.to.as_str()).collect();
            out.change.trashed.retain(|receipt| !there.contains(receipt.origin.as_str()));
            out.left.made.extend(there.into_iter().filter_map(|path| ways.remove(path)));
        }
    }

    /// The host's `items` made in `dest`, staged and checked first (`home_download`);
    /// `cut`: then put in the host's Trash, a step Undo takes back.
    fn download(&self, items: &[Source], dest: &Path, cut: bool) -> Outcome {
        let stream = match calls::take_stream(&self.scope) {
            Ok(stream) => stream,
            Err(why) => return Outcome { failed: Some(why), ..Outcome::default() },
        };
        *self.gate.stream.lock().unwrap_or_else(|e| e.into_inner()) = stream.try_clone().ok();
        if self.stopped() {
            self.gate.stop();
        }
        let progress = Progress::default();
        let mut told = Instant::now() - Duration::from_secs(1);
        let (id, gate) = (self.id, self.gate.clone());
        let conflicts = |names: &[String]| {
            self.tell(Told::Conflict(id, names.to_vec(), false));
            gate.wait_choice()
        };
        let mut tick = || {
            if told.elapsed() >= Duration::from_millis(100) {
                told = Instant::now();
                let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
                // (What there is, so far, while the host lists it.)
                let working = if progress.counting.load(Ordering::Relaxed) {
                    Working { files: load(&progress.total_items), ..Working::default() }
                } else {
                    Working { files: load(&progress.done_items), bytes: load(&progress.done_bytes), total_files: Some(load(&progress.total_items)), total_bytes: Some(load(&progress.total_bytes)) }
                };
                self.tell(Told::Working(id, working));
            }
        };
        let what = Download { items, dest, records: &self.downloads, cut, here: self.here };
        let taken = crate::home_download::take(stream, &what, conflicts, &progress, &mut tick, &self.gate.stop);
        // (From here Stop ends nothing partway: what is asked of the host is heard out.)
        self.gate.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
        let taken = match taken {
            Ok(taken) => taken,
            Err(_) if self.stopped() => return Outcome { stopped: true, ..Outcome::default() },
            Err(why) => return Outcome { failed: Some(why), ..Outcome::default() },
        };
        if let Some(originals) = taken.originals {
            let total = originals.count();
            let moved = |done: usize| self.tell(Told::LettingGo(id, done as u64, total as u64));
            moved(0);
            return let_go(originals.let_go(&mut { moved }, &self.gate.stop), self.stopped());
        }
        let mut out = Outcome { failed: taken.failed, stopped: taken.stopped, ..Outcome::default() };
        let unread = |n| olo_kit_base::words::grouped_count(n, "It couldn’t be read there.", "They couldn’t be read there.");
        let changed = |n| olo_kit_base::words::grouped_count(n, "It changed while it was read.", "They changed while they were read.");
        let left_out = [
            (!taken.changed.is_empty()).then(|| olo_kit::tr!("Some files changed on the host while they were read and weren’t copied: {}.", few(&taken.changed))),
            (!taken.unread.is_empty()).then(|| olo_kit::tr!("Some items couldn’t be read on the host and weren’t copied: {}.", few(&taken.unread))),
            left_where_it_was(&taken.skipped, None),
        ];
        let left_out: Vec<String> = left_out.into_iter().flatten().collect();
        let stay = (cut && !taken.whole).then(|| olo_kit::tr!("The originals stay on the host.").to_owned());
        // (One reason for everything missed: said alone, what it is of being in the title.
        // Of several, the notification has a line each.)
        let reasons = [(&taken.unread, unread(taken.unread.len() as u64)), (&taken.changed, changed(taken.changed.len() as u64))];
        let mut reasons: Vec<(&Vec<String>, String)> = reasons.into_iter().filter(|(names, _)| !names.is_empty()).collect();
        let missed: Vec<String> = reasons.iter().flat_map(|(names, _)| names.iter()).chain(&taken.skipped).cloned().collect();
        let one_reason = (reasons.len() == 1 && taken.skipped.is_empty()).then(|| [reasons[0].1.clone()].into_iter().chain(stay.clone()).collect::<Vec<_>>().join(" "));
        out.said = match (&one_reason, left_out.is_empty()) {
            (Some(said), _) => Some(said.clone()),
            (None, false) => Some(left_out.iter().cloned().chain(stay.clone()).collect::<Vec<_>>().join(" ")),
            (None, true) => stay.as_ref().map(|_| olo_kit::tr!("Not every item was copied, so the originals stay on the host.").to_owned()),
        };
        out.missed = (!reasons.is_empty()).then(|| Missed {
            names: and_more(&missed),
            why: one_reason.clone().unwrap_or_else(|| {
                let lines = reasons.drain(..).map(|(names, why)| olo_kit::tr!("{}: {}", and_more(names), why));
                lines.chain(left_where_it_was(&taken.skipped, None)).chain(stay).collect::<Vec<_>>().join("\n")
            }),
            one_reason: one_reason.is_some().then(|| few(&missed)),
        });
        out
    }
}

/// How letting go of a Cut's originals ended, its copies all in place: what Undo puts back,
/// and what is said of those in the host's Trash that are newer than their copies, and of
/// those that stayed. (`stopped`: by the person, so nothing went wrong with these.)
fn let_go(ended: LetGo, stopped: bool) -> Outcome {
    let LetGo { went, newer, stayed, why, lost } = ended;
    let in_trash = match &newer[..] {
        [] => None,
        [one] => Some(olo_kit::tr!("“{}” changed on the host after it was copied. The newer version is in the host’s Trash.", one)),
        _ => Some(olo_kit::tr!("Some items changed on the host after they were copied. The newer versions are in the host’s Trash: {}.", few(&newer))),
    };
    let rest = if lost {
        Some(olo_kit::tr!("Copied, but the connection ended while the host moved the originals to its Trash. Some may still be in the folder.").to_owned())
    } else if stayed.is_empty() {
        None
    } else if went.is_empty() && newer.is_empty() {
        Some(olo_kit::tr!("The originals stay on the host.").to_owned())
    } else {
        Some(olo_kit::tr!("Some originals stay on the host: {}. The others are in its Trash.", few(&stayed)))
    };
    let why = why.filter(|_| !lost && !stopped);
    let said: Vec<String> = in_trash.iter().cloned().chain(rest).chain(why).collect();
    Outcome {
        change: Change { trashed: went, ..Change::default() },
        said: (!said.is_empty()).then(|| said.join(" ")),
        said_failed: lost || !stopped || in_trash.is_some(),
        newer: in_trash.map(|said| (and_more(&newer), said)),
        lost,
        ..Outcome::default()
    }
}

/// An act as the host's stream asks it.
fn ask_of(id: u64, act: Act) -> Ask {
    match act {
        Act::Transfer(op, sources, dest) => Ask::Transfer { id, op, sources, dest },
        Act::Trash(items) => Ask::Trash { id, items },
        Act::Restore(items) => Ask::Restore { id, items },
        Act::EmptyTrash(asked) => Ask::EmptyTrash { id, only: Some(asked.items) },
        Act::Rename(source, name) => Ask::Rename { id, path: source.path, name, ident: source.ident },
        // (A step's parts are asked one at a time: `Work::take_back`.)
        Act::TakeBack(change) if !change.placed.is_empty() => Ask::Return { id, items: change.placed },
        Act::TakeBack(change) => Ask::PutBack { id, receipts: change.trashed },
        Act::Download { .. } => unreachable!("a download is no ask of the folders stream"),
    }
}

/// The first of `names`, and how many more there are: what a title has room for.
fn and_more(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first, more @ ..] => format!("{first} {}", olo_kit::tr!("and {} more", more.len())),
    }
}

/// The first four of `names`, and how many more there are: what a status line has room for.
fn few(names: &[String]) -> String {
    let shown = names.iter().take(4).map(String::as_str).collect::<Vec<_>>().join(", ");
    if names.len() > 4 { format!("{shown} {}", olo_kit::tr!("and {} more", names.len() - 4)) } else { shown }
}

/// What a change says it left where it was: a move's original that partly stayed, and
/// what it passed over.
fn left_where_it_was(skipped: &[String], left: Option<&str>) -> Option<String> {
    let stayed = left.map(|path| {
        let name = path.rsplit('/').next().unwrap_or(path);
        olo_kit::tr!("{} was moved, but part of the original stayed behind.", olo_kit::tr!("“{}”", name))
    });
    let skipped = (!skipped.is_empty()).then(|| olo_kit::tr!("Some items weren’t copied (a device, a socket or a pipe): {}.", few(skipped)));
    match (stayed, skipped) {
        (Some(stayed), Some(skipped)) => Some(format!("{stayed} {skipped}")),
        (stayed, skipped) => stayed.or(skipped),
    }
}

/// Why a change ended partway, in words, where that wasn't the person's Stop.
fn refusal(stopped: Option<Stopped>) -> Option<String> {
    let why = stopped.filter(|why| why.code != "stopped")?;
    const REMOVAL: &str = "” couldn’t be removed: ";
    if matches!(why.code.as_str(), "failed" | "busy") && olo_kit_base::words::current().code != "en" {
        let Some(error) = &why.removal else {
            // Older hosts supply only text. A second separator could be part
            // of the file name or the diagnostic, so keep the whole message.
            if why.words.starts_with('“') && why.words.match_indices(REMOVAL).nth(1).is_some() {
                return Some(why.words);
            }
            return Some(olo_kit_base::words::of_said(&why.words));
        };
        let reason = match error.errno {
            libc::EACCES => olo_kit::words::tr("you don’t have permission"),
            libc::EPERM => olo_kit::words::tr("Operation not permitted"),
            libc::EIO => olo_kit::words::tr("Input/output error"),
            libc::EBUSY => olo_kit::words::tr("Device or resource busy"),
            libc::EROFS => olo_kit::words::tr("Read-only file system"),
            libc::ENOSPC => olo_kit::words::tr("No space left on device"),
            libc::ENOTEMPTY => olo_kit::words::tr("The folder isn’t empty"),
            libc::ENOENT => olo_kit::words::tr("No such file or folder"),
            _ => {
                // Accept a host diagnostic only after the complete, known name.
                let prefix = format!("“{}{REMOVAL}", error.name);
                let Some(detail) = why.words.strip_prefix(prefix.as_str()).and_then(|s| s.strip_suffix('.')) else {
                    return Some(why.words);
                };
                return Some(olo_kit::tr!("“{}” couldn’t be removed: {}.", error.name, detail));
            }
        };
        return Some(olo_kit::tr!("“{}” couldn’t be removed: {}.", error.name, olo_kit::tr!("{} ({})", reason, error.errno)));
    }
    Some(olo_kit_base::words::of_said(&why.words))
}

/// What a change of one ask did, as Undo keeps it.
fn outcome_of(act: &Act, ended: Ended) -> Outcome {
    let mut out = Outcome::default();
    match ended {
        Ended::Done { placed, skipped, left, stopped, .. } => {
            out.placed = placed.iter().map(|p| p.to.clone()).collect();
            let replaced: Vec<TrashReceipt> = placed.iter().filter_map(|p| p.replaced.clone()).collect();
            match act {
                Act::Transfer(TransferOp::Move, ..) => out.change.placed = placed,
                _ => out.change.made = placed.into_iter().map(|p| Source { path: p.to, ident: p.ident }).collect(),
            }
            out.change.trashed = replaced;
            out.stopped = stopped.as_ref().is_some_and(|why| why.code == "stopped");
            out.said = left_where_it_was(if out.stopped { &[] } else { &skipped }, left.as_deref());
            out.failed = refusal(stopped);
        }
        Ended::Trashed { receipts, stopped } => {
            out.change.trashed = receipts;
            out.stopped = stopped.as_ref().is_some_and(|why| why.code == "stopped");
            out.failed = refusal(stopped);
        }
        Ended::Renamed { path, ident } => {
            if let Act::Rename(source, _) = act {
                out.change.placed = vec![Placed { from: source.path.clone(), to: path.clone(), ident, replaced: None }];
            }
            out.placed = vec![path];
        }
        Ended::Refused(code, why) => {
            out.name_refused = matches!(act, Act::Rename(..)) && matches!(code.as_str(), "taken" | "not_a_name");
            out.failed = Some(why);
        }
        Ended::Lost(why) => {
            out.failed = Some(why);
            out.lost = true;
        }
    }
    out
}

/// A host has one worker while it has changes: one at a time, in order.
type Queue = HashMap<String, VecDeque<Work>>;

fn queue() -> &'static Mutex<Queue> {
    static QUEUE: OnceLock<Mutex<Queue>> = OnceLock::new();
    QUEUE.get_or_init(Mutex::default)
}

/// `work` queued on its host's worker: whether it waits behind another.
fn enqueue(work: Work) -> bool {
    use std::collections::hash_map::Entry;
    let host = work.scope.host.clone();
    {
        let mut queue = queue().lock().unwrap_or_else(|e| e.into_inner());
        match queue.entry(host.clone()) {
            Entry::Occupied(mut pending) => {
                pending.get_mut().push_back(work);
                return true;
            }
            Entry::Vacant(slot) => {
                slot.insert(VecDeque::from([work]));
            }
        }
    }
    let key = host.clone();
    let started = std::thread::Builder::new().name("armada-home-ops".into()).spawn(move || {
        loop {
            let work = {
                let mut queue = queue().lock().unwrap_or_else(|e| e.into_inner());
                match queue.get_mut(&key).and_then(VecDeque::pop_front) {
                    Some(work) => work,
                    None => {
                        queue.remove(&key);
                        return;
                    }
                }
            };
            work.run();
        }
    });
    if let Err(error) = started
        && let Some(works) = queue().lock().unwrap_or_else(|e| e.into_inner()).remove(&host)
    {
        for work in works {
            work.ended(Outcome { failed: Some(error.to_string()), left: work.step(), ..Outcome::default() });
        }
    }
    false
}

/// `id`, still waiting for its host's worker, taken off.
fn withdraw(host: &str, id: u64) -> Option<Work> {
    let mut queue = queue().lock().unwrap_or_else(|e| e.into_inner());
    let pending = queue.get_mut(host)?;
    pending.remove(pending.iter().position(|work| work.id == id)?)
}

/// Empty Trash asked in File Manager `win`: what is in the host's Trash listed there, with
/// what is `coming` to it, then the question ([`ArmadaApp::confirm_empty_host_trash`]).
/// What the pane lists isn't all: it leaves out hidden items, which go too, and may not
/// have come yet.
fn list_host_trash(win: u64, scope: Scope, coming: Vec<Receipts>, counted: bool, cx: &mut Cx<ArmadaApp>) {
    let of = scope.clone();
    let list = move || Ok(InTrash { items: calls::in_trash(&of)?, coming, counted });
    cx.work(list, move |listed| Msg::HomeTrashListed(win, scope, listed));
}

impl ArmadaApp {
    /// Whether `host`'s File Managers change its files: connected to it, its daemon new
    /// enough.
    pub(crate) fn files_can_change(&self, host: &str) -> bool {
        self.conn.is_some() && self.connected_host_id.as_deref() == Some(host) && self.status.as_ref().is_some_and(|s| s.home_files && s.home_changes)
    }

    /// The note under the Files menu's first change where it changes nothing (U3).
    pub(crate) fn files_change_note(&self, cx: &mut Cx<Self>) -> Option<String> {
        let fm = self.shown_file_manager()?;
        let host = self.host_in_sentence(&fm.host);
        if self.connected_host_id.as_deref() == Some(fm.host.as_str()) && self.status.as_ref().is_some_and(|s| s.home_files && !s.home_changes) {
            return Some(match host {
                Some(name) => olo_kit::tr!("Update Olo on {} to change files here.", name),
                None => olo_kit::tr!("Update Olo on this computer to change files here.").to_owned(),
            });
        }
        let view = fm.view.read(cx);
        let inside = view.pane.as_ref().is_some_and(|p| olo_folder_view::fs::starts_with_dir(&view.current_dir(), &p.within));
        (!inside && self.files_can_change(&fm.host)).then(|| match host {
            Some(name) => olo_kit::tr!("Files can be changed only inside the home folder on {}.", name),
            None => olo_kit::tr!("Files can be changed only inside the home folder on this computer.").to_owned(),
        })
    }

    /// `host`'s name as the person knows it.
    pub(crate) fn host_name(&self, host: &str) -> String {
        self.config.hosts.iter().find(|h| h.id == host).map_or_else(|| host.to_owned(), crate::config::HostEntry::shown_label)
    }

    /// `host`'s name for a sentence about it: none for this computer, whose sentences
    /// are whole words of their own.
    pub(crate) fn host_in_sentence(&self, host: &str) -> Option<String> {
        match self.config.hosts.iter().find(|h| h.id == host) {
            Some(h) if h.is_this_computer() => None,
            _ => Some(self.host_name(host)),
        }
    }

    /// The host of File Manager `win`, where its files can be changed now.
    fn changing_in(&self, win: u64) -> Option<Scope> {
        let fm = self.file_managers.iter().find(|f| f.id == win)?;
        crate::file_manager::scope(&fm.host).filter(|_| self.files_can_change(&fm.host))
    }

    /// A job a File Manager's view asked (`win`: the view): the change it began.
    pub(crate) fn file_manager_job(&mut self, win: u64, kind: JobKind, paths: Vec<PathBuf>, dest: Option<PathBuf>, cx: &mut Cx<Self>) -> Option<u64> {
        let scope = self.changing_in(win)?;
        let items = match calls::sources(&scope.host, &paths, NOT_CHANGED_HERE) {
            Ok(items) => items,
            Err(why) => {
                self.say(why, true, cx);
                return None;
            }
        };
        self.host_job(win, scope, kind, items, dest, cx)
    }

    fn host_job(&mut self, win: u64, scope: Scope, kind: JobKind, items: Vec<Source>, dest: Option<PathBuf>, cx: &mut Cx<Self>) -> Option<u64> {
        let host = &scope.host;
        let (act, why) = match kind {
            JobKind::Copy | JobKind::Move => {
                let dest = calls::relative(host, &dest?).ok()?;
                let op = if kind == JobKind::Move { TransferOp::Move } else { TransferOp::Copy };
                (Act::Transfer(op, items, dest), Why::Do(if kind == JobKind::Move { "Move" } else { "Copy" }))
            }
            JobKind::Duplicate => (Act::Transfer(TransferOp::Duplicate, items, String::new()), Why::Do("Duplicate")),
            JobKind::Trash => (Act::Trash(items), Why::Do("Move to Trash")),
            JobKind::Restore => (Act::Restore(items), Why::Do("Restore")),
            // (What was asked of the host before and isn't done yet may change what is there,
            // a Cut's download by its originals: no number then.)
            JobKind::EmptyTrash => {
                let before: Vec<&Op> = self.home_ops.iter().filter(|op| op.scope == scope && (op.download.is_none() || matches!(op.why, Why::Do(_)))).collect();
                let coming = before.iter().filter_map(|op| op.trashing.clone()).collect();
                list_host_trash(win, scope, coming, before.is_empty(), cx);
                return None;
            }
            // (Removed for good only from the host's Trash, by Empty Trash.)
            JobKind::Delete => return None,
        };
        Some(self.start_op(win, scope, act, why, cx))
    }

    /// A name edited in place in File Manager `win`, taken.
    pub(crate) fn file_manager_rename(&mut self, win: u64, path: PathBuf, name: String, cx: &mut Cx<Self>) {
        let Some(scope) = self.changing_in(win) else { return };
        if name.is_empty() || olo_folder_view::fs::leaf_name(&path) == name {
            return;
        }
        let item = match calls::sources(&scope.host, std::slice::from_ref(&path), NOT_CHANGED_HERE) {
            Ok(mut items) => items.remove(0),
            Err(why) => return self.say(why, true, cx),
        };
        let id = self.start_op(win, scope, Act::Rename(item, name.clone()), Why::Do("Edit Name"), cx);
        if let Some(op) = self.home_ops.iter_mut().find(|o| o.id == id) {
            op.rename = Some((path, name));
        }
    }

    /// Made in a File Manager there and then (a new folder): Undo puts it in the Trash.
    pub(crate) fn file_manager_made(&mut self, name: String, paths: Vec<PathBuf>) {
        let Some(host) = paths.first().and_then(|p| RexPath::from_remote_path(p)).filter(|r| r.scheme == RemoteScheme::Armada).map(|r| r.host) else { return };
        let made: Vec<Source> = paths.iter().filter_map(|path| calls::made(&host, path)).collect();
        if made.is_empty() {
            return;
        }
        let name = if name == olo_kit::words::tr("New Folder") { "New Folder".to_owned() } else { name };
        self.host_undo.entry(host).or_default().done(name, Change { made, ..Change::default() });
    }

    /// Empty Trash on a host, asked first (Cancel the default, last), of what is `listed`
    /// there. An empty one is said so, and nothing asked.
    pub(crate) fn confirm_empty_host_trash(&mut self, win: u64, scope: Scope, listed: Result<InTrash, String>, cx: &mut Cx<Self>) {
        if !olo_kit::tracker::can_empty_trash() || !scope.is_current() {
            return;
        }
        let listed = match listed {
            Err(why) => return self.say(why, true, cx),
            Ok(listed) if listed.items.is_empty() && listed.coming.is_empty() => return self.say(olo_kit::tr!("The Trash is empty.").to_owned(), false, cx),
            Ok(listed) => listed,
        };
        let count = listed.counted.then_some(listed.items.len() as u64);
        let title = match self.host_in_sentence(&scope.host) {
            Some(name) => olo_kit::tr!("Empty the Trash on {}?", name),
            None => olo_kit::tr!("Empty the Trash on this computer?").to_owned(),
        };
        let body = match count {
            Some(n) => olo_kit_base::words::grouped_count(n, "The item in it is deleted for good.", "The {n} items in it are deleted for good."),
            None => olo_kit::tr!("The items in it are deleted for good.").to_owned(),
        };
        let to = cx.messenger();
        let _ = olo_kit::widgets::open_alert(cx, &title, "warning", &body, &["Empty Trash", "Cancel"], move |answer, _| {
            if *answer == Some(0) {
                to.send(Msg::HomeEmptyTrash(win, scope.clone(), listed.clone()));
            }
        });
    }

    /// Empty Trash confirmed: of the Trash the question named, and of what was asked about in
    /// it.
    pub(crate) fn empty_host_trash(&mut self, win: u64, scope: Scope, listed: InTrash, cx: &mut Cx<Self>) {
        if olo_kit::tracker::can_empty_trash() && scope.is_current() && self.files_can_change(&scope.host) {
            self.start_op(win, scope, Act::EmptyTrash(listed), Why::Plain, cx);
        }
    }

    /// Undo (or Redo) on the shown File Manager's host.
    pub(crate) fn host_undo_redo(&mut self, redo: bool, cx: &mut Cx<Self>) {
        let Some(win) = self.shown_file_manager().map(|f| f.id) else { return };
        let Some(scope) = self.changing_in(win) else { return };
        let Some(history) = self.host_undo.get_mut(&scope.host) else { return };
        let Some(step) = (if redo { history.take_redo() } else { history.take_undo() }) else { return };
        let why = if redo { Why::Redo(step.name) } else { Why::Undo(step.name) };
        self.start_op(win, scope, Act::TakeBack(step.change), why, cx);
    }

    /// What change `op` did, kept for Undo (or Redo), and what of a step it was to take back
    /// is `left`: there to ask again.
    fn keep_change(&mut self, op: &Op, change: Change, left: Change) {
        if !op.scope.is_current() {
            return;
        }
        let (purpose, name) = match &op.why {
            Why::Do(name) => (Purpose::Do, (*name).to_owned()),
            Why::Undo(name) => (Purpose::Undo, name.clone()),
            Why::Redo(name) => (Purpose::Redo, name.clone()),
            Why::Plain => return,
        };
        if change.is_empty() && left.is_empty() {
            return;
        }
        let history = self.host_undo.entry(op.scope.host.clone()).or_default();
        if !change.is_empty() {
            history.record(purpose, name.clone(), change);
        }
        if !left.is_empty() {
            history.put_back(purpose, name, left);
        }
    }

    /// `host` is disconnected, or is another computer from now: what was asked of it is
    /// stopped, and its Undo is gone.
    pub(crate) fn end_changes_of(&mut self, host: &str, cx: &mut Cx<Self>) {
        self.forget_host_undo(host);
        let ids: Vec<_> = self.home_ops.iter().filter(|op| op.scope.host == host).map(|op| op.id).collect();
        for id in ids {
            self.home_op_told(Told::Stop(id), cx);
        }
    }

    /// Edit ▸ Undo's and Redo's names for the shown File Manager's host (none: nothing to
    /// take back, or it isn't connected).
    pub(crate) fn host_undo_names(&self) -> (Option<String>, Option<String>) {
        let Some(host) = self.shown_file_manager().map(|f| f.host.as_str()).filter(|h| self.files_can_change(h)) else { return (None, None) };
        let Some(history) = self.host_undo.get(host) else { return (None, None) };
        (history.next_undo().map(|s| s.name.clone()), history.next_redo().map(|s| s.name.clone()))
    }

    /// `host`'s connection let go: its Undo with it.
    pub(crate) fn forget_host_undo(&mut self, host: &str) {
        self.host_undo.remove(host);
    }

    /// The File Manager a download of `host`'s shows in: the one shown, else any of the
    /// host's.
    fn pane_for(&self, host: &str) -> Option<u64> {
        self.shown_file_manager().filter(|f| f.host == host).or_else(|| self.file_managers.iter().find(|f| f.host == host)).map(|f| f.id)
    }

    /// Another app claimed a promise of a host's items (`paths`; `cut`: as they were then) in
    /// a folder of its: they're made there once it has heard so, their progress in a File
    /// Manager of the host's.
    pub(crate) fn promise_claimed(&mut self, scope: Scope, paths: Vec<PathBuf>, cut: Option<Result<Vec<Source>, String>>, claim: olo_kit_base::promise::Claim, cx: &mut Cx<Self>) {
        // (Another computer by now, or its File Manager closed since: said as gone.)
        if !scope.is_current() || self.pane_for(&scope.host).is_none() {
            return claim.refuse(None);
        }
        if !self.files_can_change(&scope.host) {
            return claim.refuse(Some(calls::not_connected(self.host_in_sentence(&scope.host).as_deref())));
        }
        let is_cut = cut.is_some();
        // (Copied, they are what is there by now.)
        let copied = || calls::sources(&scope.host, &paths, NOT_COPIED_HERE).map(|items| items.into_iter().map(|item| Source { ident: None, ..item }).collect());
        let items = match cut.unwrap_or_else(copied) {
            Ok(items) => items,
            Err(why) => return claim.refuse(Some(why)),
        };
        let names: Vec<String> = paths.iter().map(|p| olo_folder_view::fs::leaf_name(p)).collect();
        let mut pasted = Pasted { scope, items, dest: claim.dest.clone(), cut: is_cut, names: and_more(&names), held: Mutex::default() };
        let to = cx.messenger();
        claim.take_on(move |held| {
            pasted.held = Mutex::new(Some(held));
            to.send(Msg::HomeOp(Told::Go(Arc::new(pasted))));
        });
    }

    fn start_op(&mut self, win: u64, scope: Scope, act: Act, why: Why, cx: &mut Cx<Self>) -> u64 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let gate = Arc::new(Gate::default());
        let doing = Doing::of(&act);
        let (count, trashing) = match &act {
            Act::Trash(items) => (Some(items.len() as u64), Some(Receipts::default())),
            _ => (None, None),
        };
        let downloading = matches!(act, Act::Download { .. }).then(Downloading::begin);
        let here = self.config.hosts.iter().any(|h| h.id == scope.host && h.is_local());
        let work = Work { id, scope: scope.clone(), act, gate: gate.clone(), to: cx.messenger(), downloads: self.files.downloads.clone(), here, trashing: trashing.clone(), _downloading: downloading };
        let mut op = Op { id, win, scope, doing, count, gate, phase: Phase::Queued, shown: false, alert: None, why, download: None, rename: None, trashing, cut: None, promise: None };
        if enqueue(work) {
            op.shown = true;
        } else {
            op.phase = op.begun();
        }
        self.home_ops.push(op);
        cx.invalidate();
        id
    }

    /// File Manager `win` closed: its changes stopped (each says what it did, and Undo
    /// keeps it).
    pub(crate) fn stop_ops_in(&mut self, win: u64, cx: &mut Cx<Self>) {
        let ids: Vec<_> = self.home_ops.iter().filter(|op| op.win == win).map(|op| op.id).collect();
        for id in ids {
            self.home_op_told(Told::Stop(id), cx);
        }
    }

    /// A download another app asked for, begun.
    fn begin_pasted(&mut self, pasted: &Pasted, cx: &mut Cx<Self>) {
        let Pasted { scope, items, dest, cut, names, held } = pasted;
        let held = held.lock().unwrap_or_else(|e| e.into_inner()).take();
        let name = self.host_in_sentence(&scope.host);
        let win = self.pane_for(&scope.host).filter(|_| scope.is_current() && self.files_can_change(&scope.host));
        let Some(win) = win else { return self.say(calls::not_connected(name.as_deref()), true, cx) };
        let act = Act::Download { items: items.clone(), dest: dest.clone(), cut: *cut };
        let id = self.start_op(win, scope.clone(), act, if *cut { Why::Do("Move to Trash") } else { Why::Plain }, cx);
        if let Some(op) = self.home_ops.iter_mut().find(|o| o.id == id) {
            op.download = Some((name, names.clone()));
            // (Cut, it is there to paste again if none of it goes from the host.)
            match held {
                Some(held) if *cut => op.promise = Some(held),
                Some(held) => drop(held.use_up()),
                None => {}
            }
        }
    }

    pub(crate) fn home_op_told(&mut self, told: Told, cx: &mut Cx<Self>) {
        let id = match &told {
            Told::Go(pasted) => return self.begin_pasted(pasted, cx),
            Told::Started(id) | Told::Slow(id) | Told::Working(id, _) | Told::LettingGo(id, ..) | Told::Conflict(id, ..) | Told::Choice(id, _) | Told::Done(id, _) | Told::Stop(id) => *id,
        };
        let Some(at) = self.home_ops.iter().position(|op| op.id == id) else { return };
        let op = &mut self.home_ops[at];
        let stopping = matches!(op.phase, Phase::Stopping);
        match told {
            Told::Started(_) => {
                if !op.shown {
                    cx.after(SHOWN_AFTER, Msg::HomeOp(Told::Slow(id)));
                }
                if !stopping {
                    op.phase = op.begun();
                }
            }
            Told::Slow(_) => op.shown = true,
            Told::Working(_, working) if !stopping => op.phase = Phase::Working(working),
            Told::LettingGo(_, done, total) => {
                op.doing = Doing::Trash;
                op.count = Some(total);
                if !stopping {
                    op.phase = Phase::Working(Working { files: done, total_files: Some(total), ..Working::default() });
                }
            }
            Told::Conflict(_, names, cannot_replace) if !stopping => {
                op.phase = Phase::Conflict;
                op.shown = true;
                let count = names.len();
                let shown = names.iter().take(4).map(|n| n.chars().filter(|c| !c.is_control()).take(75).collect::<String>()).collect::<Vec<_>>().join("\n");
                let mut message = if count == 1 { olo_kit::tr!("“{}” is already taken.", shown) } else { format!("{}\n\n{}", olo_kit::tr!("{} names are already taken.", count), shown) };
                if count > 4 {
                    message.push_str(&format!("\n{}", olo_kit::tr!("and {} more", count - 4)));
                }
                if cannot_replace {
                    message.push_str(&format!("\n\n{}", olo_kit::tr!("Replace applies to files only. It skips the other conflicts.")));
                }
                let to = cx.messenger();
                // A desktop drop can start behind another window. Bring
                // Armada forward first so the alert gets the keyboard.
                cx.activate_window();
                op.alert = olo_kit::widgets::open_alert(cx, op.doing.conflicts(), "warning", &message, &["Stop", "Skip", "Replace", "Keep Both"], move |answer, _| {
                    let choice = match answer {
                        Some(1) => Choice::Skip,
                        Some(2) => Choice::Replace,
                        Some(3) => Choice::KeepBoth,
                        _ => Choice::Stop,
                    };
                    to.send(Msg::HomeOp(Told::Choice(id, choice)));
                });
                if op.alert.is_none() {
                    op.gate.choose(Choice::Stop);
                }
            }
            Told::Choice(_, choice) => {
                op.alert.take();
                op.gate.choose(choice);
                op.phase = if choice == Choice::Stop { Phase::Stopping } else { op.begun() };
            }
            Told::Stop(_) => {
                if let Some(alert) = op.alert.take() {
                    alert.close(cx);
                }
                op.gate.stop();
                op.phase = Phase::Stopping;
                if let Some(work) = withdraw(&op.scope.host, id) {
                    let op = self.home_ops.remove(at);
                    self.keep_change(&op, Change::default(), work.step());
                }
            }
            Told::Done(_, outcome) => {
                let op = self.home_ops.remove(at);
                if let Some(alert) = &op.alert {
                    alert.close(cx);
                }
                self.op_done(op, *outcome, cx);
            }
            _ => {}
        }
        cx.invalidate();
    }

    fn op_done(&mut self, mut op: Op, outcome: Outcome, cx: &mut Cx<Self>) {
        // (A Cut none of which has gone from where it was is there to paste again.)
        let moved = !outcome.change.is_empty() || outcome.newer.is_some() || outcome.lost;
        if let Some(held) = op.promise.take().filter(|_| moved) {
            held.use_up();
        }
        let cut = op.cut.take().filter(|_| moved).map(|held| {
            let clip = (held.id, held.token.clone());
            held.spent();
            clip
        });
        // (What it did is kept for Undo, even stopped partway.)
        self.keep_change(&op, outcome.change, outcome.left);
        // (A step that only put there what is gone for good is no step any more.)
        if op.scope.is_current()
            && !outcome.emptied.is_empty()
            && let Some(history) = self.host_undo.get_mut(&op.scope.host)
        {
            let gone: HashSet<&Trashed> = outcome.emptied.iter().collect();
            history.retain(|step| !step.placed.is_empty() || !step.made.is_empty() || step.trashed.iter().any(|receipt| !gone.contains(&receipt.trashed())));
        }
        if op.scope.is_current() && !outcome.placed.is_empty() {
            let paths: Vec<PathBuf> = outcome.placed.iter().map(|p| calls::view_of(&op.scope.host, p)).collect();
            if let Some((clip, Some(token))) = cut.filter(|_| outcome.failed.is_none() && !outcome.stopped) {
                self.moved_as_copied(clip, token, op.scope.clone(), paths.clone());
            }
            if let Some(fm) = self.file_managers.iter().find(|f| f.id == op.win) {
                fm.view.send(cx, FolderMsg::Select(paths));
            }
        }
        if let Some((path, typed)) = op.rename.as_ref().filter(|_| outcome.name_refused) {
            self.name_refused(op.win, path, typed, outcome.failed.as_deref().unwrap_or_default(), cx);
            return;
        }
        // (Not where it was refused something before the Stop, or a move got as far as having
        // part of an item in both places: “Stopped.” alone wouldn't say so.)
        if outcome.stopped && outcome.failed.is_none() {
            let parted = outcome.said.filter(|_| op.download.is_none());
            return self.say(parted.unwrap_or_else(|| olo_kit::tr!("Stopped.").to_owned()), false, cx);
        }
        // (A drop on another app's window: said on the desktop too, where it was dropped.)
        let title = |names: &str| match op.download.as_ref().and_then(|(host, _)| host.as_ref()) {
            Some(host) => olo_kit::tr!("Couldn’t copy “{}” from {}", names, host),
            None => olo_kit::tr!("Couldn’t copy “{}”", names),
        };
        match (outcome.failed, outcome.missed, &op.download) {
            // (All of a download that failed, or what didn't come of it, and why.)
            (Some(why), _, Some((_, names))) => {
                let title = title(names);
                self.say(olo_kit::tr!("{}: {}", title, why), true, cx);
                self.note_said(title, why, cx);
            }
            (None, Some(missed), Some(_)) => {
                // (Of several reasons, each names in the status line what it is of.)
                let said = outcome.said.unwrap_or_default();
                self.say(missed.one_reason.map_or_else(|| said.clone(), |names| olo_kit::tr!("{}: {}", title(&names), said)), true, cx);
                self.note_said(title(&missed.names), missed.why, cx);
            }
            (Some(why), ..) => self.say(why, true, cx),
            _ => {
                if let Some(said) = outcome.said {
                    self.say(said, outcome.said_failed, cx);
                }
                if let Some((names, said)) = outcome.newer {
                    self.note_said(names, said, cx);
                }
            }
        }
    }

    /// Items cut and moved on their own host (`scope`), still on the clipboard as they were
    /// (clip `clip`, its promise `token`'s): there as they are now (`moved`), to paste again as
    /// copied. What has been copied since, here or in another program, stays.
    fn moved_as_copied(&self, clip: u64, token: String, scope: Scope, moved: Vec<PathBuf>) {
        olo_kit::clipboard::replace_own(move |own| {
            let is_ours = own.entries().iter().any(|entry| match entry {
                olo_kit::ClipboardEntry::Data(form) => form.mime == olo_kit_base::promise::MIME && olo_kit_base::promise::Offer::read(&form.bytes).is_some_and(|offer| offer.token == token),
                _ => false,
            });
            // (Its host another computer by now: left.)
            let clip = (is_ours && scope.is_current()).then(|| crate::file_manager::clip_in_place_of(clip, &moved))??;
            Some(olo_folder_view::clip_item(clip))
        });
    }

    /// The host refused `typed` as the name of the item at `path`, and `why`: said, and
    /// there to edit again if the person is still at it, in File Manager `win`.
    fn name_refused(&mut self, win: u64, path: &Path, typed: &str, why: &str, cx: &mut Cx<Self>) {
        self.say(olo_kit::tr!("Couldn’t rename “{}”: {}", olo_folder_view::fs::leaf_name(path), why), true, cx);
        let Some(fm) = self.shown_file_manager().filter(|fm| fm.id == win) else { return };
        let v = fm.view.read(cx);
        if v.editing.is_none() && !v.editing_location() && v.selected_paths() == [path.to_owned()] {
            fm.view.send(cx, FolderMsg::EditNameAgain(path.to_owned(), typed.to_owned()));
        }
    }

    /// The row of File Manager `win`'s change: what it is doing, a bar of how far it has
    /// gone, and Stop (Escape too). None where it has none that shows.
    pub(crate) fn op_progress(&self, win: u64, compact: bool, cx: &mut Cx<Self>) -> Option<Element> {
        let first = self.home_ops.iter().find(|op| op.win == win && op.shows())?;
        let editing = self.shown_file_manager().is_some_and(|fm| fm.view.read(cx).editing_location());
        let can_stop = !matches!(first.phase, Phase::Stopping);
        let escape = cx.msg::<olo_kit::KeyDownEvent>(Msg::HomeOp(Told::Stop(first.id)));
        let stop = Button::new("Stop").small().beside(olo_kit::style::PLAIN_SIZE).enabled(can_stop).on_click(cx.msg(Msg::HomeOp(Told::Stop(first.id))));
        let bar_height = if compact { 6.0 } else { 8.0 };
        let working = matches!(first.phase, Phase::Working(_));
        let content = match &first.phase {
            Phase::Working(w) => {
                let fraction = match (w.total_bytes, w.total_files) {
                    (Some(total), _) if total > 0 => w.bytes as f32 / total as f32,
                    (_, Some(total)) if total > 0 => w.files as f32 / total as f32,
                    _ => 0.0,
                };
                let trailing = match (w.total_bytes, w.total_files) {
                    (Some(total), _) if total > 0 => olo_kit::tr!("{} of {}", format_size(w.bytes), format_size(total)),
                    (_, Some(total)) if total > 1 => olo_kit::tr!("{} of {} items", olo_kit_base::numbers::integer(w.files), olo_kit_base::numbers::integer(total)),
                    // (One item, or what there is, still being counted.)
                    (_, Some(_)) => String::new(),
                    _ if w.files == 0 => String::new(),
                    _ => olo_kit_base::words::grouped_count(w.files, "1 item", "{n} items"),
                };
                let bar = StatusBar::new(fraction);
                let bar = match (first.doing, w.total_files) {
                    (Doing::Trash, Some(total)) => bar.label(olo_kit::tr!("Moving {} to the Trash", olo_kit_base::words::grouped_count(total, "1 item", "{n} items"))),
                    (doing, _) => bar.label(doing.working()),
                };
                bar.trailing(trailing).bar_height(bar_height).color(olo_kit::style::neutral_bar(&olo_kit::theme::palette())).into_element()
            }
            phase => {
                let label = match phase {
                    Phase::Queued => first.doing.queued(),
                    Phase::Conflict => "Waiting for Your Choice…",
                    _ => "Stopping…",
                };
                StringView::new(label).cut(true).into_element()
            }
        };
        let row = div().flex().flex_row().gap(px(m::SPACING)).flex_shrink_0().w_full();
        let content = div().flex_1().min_w_0().child(content);
        let (row, content) = if working {
            let under_bar = (olo_kit::widgets::SMALL_BUTTON_HEIGHT - bar_height) / 2.0;
            (row.items_end(), content.pb(px(under_bar)))
        } else {
            (row.items_center(), content)
        };
        Some(
            row.on_window_key_down(move |event: &olo_kit::KeyDownEvent, cx: &mut olo_kit::WindowCx| {
                if can_stop && !editing && event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    escape(event, cx);
                }
            })
            .child(content)
            .child(div().flex_shrink_0().child(stop))
            .into_element(),
        )
    }

    /// Whether `paths`, pasted in File Manager `win`, are a host's items: its own host's, a
    /// copy or a move there, if they are what was last copied or cut of this connection of
    /// its (the clipboard's addresses alone would name another computer's too, once the
    /// host's address is edited); or another host's (refused).
    pub(crate) fn incoming_host_items(&mut self, win: u64, dest: &std::path::Path, paths: &[PathBuf], cut: bool, cx: &mut Cx<Self>) -> bool {
        let remote: Vec<RexPath> = paths.iter().filter_map(|p| RexPath::from_remote_path(p)).collect();
        if remote.is_empty() {
            return false;
        }
        let Some(host) = self.file_managers.iter().find(|f| f.id == win).map(|f| f.host.clone()) else { return true };
        if remote.len() != paths.len() || remote.iter().any(|r| r.scheme != RemoteScheme::Armada || r.host != host) {
            self.say(olo_kit::tr!("Items of another host can’t be copied here. Copy them to this computer first.").to_owned(), true, cx);
            return true;
        }
        let Some(scope) = self.changing_in(win) else { return true };
        match paste_of(&scope, paths, cut) {
            Paste::Copy => drop(self.file_manager_job(win, JobKind::Copy, paths.to_vec(), Some(dest.to_owned()), cx)),
            Paste::Cut(held, items) => {
                let id = self.host_job(win, scope, JobKind::Move, items, Some(dest.to_owned()), cx);
                if let Some(op) = self.home_ops.iter_mut().find(|op| Some(op.id) == id) {
                    op.cut = Some(held);
                }
            }
            // (Pasted twice: its row says it is on its way.)
            Paste::Moving => {}
            Paste::Gone => self.say(olo_kit::tr!("Couldn’t copy from {}. Copy the items there again.", crate::file_manager::label_of(&host)), true, cx),
            Paste::Refused(why) => self.say(why, true, cx),
        }
        true
    }
}

#[cfg(test)]
#[path = "home_ops_tests.rs"]
pub(crate) mod tests;
