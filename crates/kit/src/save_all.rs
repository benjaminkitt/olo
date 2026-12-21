//! Save All's act: one Quit, Close All or closing of a window that holds
//! others, over an app's documents, run on the looper that knows them.
//!
//! The kit's question ([`ask_to_save_all`](crate::widgets::ask_to_save_all))
//! asks about two or more documents. The act is what comes around it. It
//! counts the windows it would close (each answers from its own fields),
//! then closes them when nothing is unsaved, asks the one unsaved
//! document's own question when one is, and asks the question about
//! several when more are. An answer covers what it showed: Don’t Save
//! closes only windows still at the revision the question saw, and after
//! Save All the act counts again before anything closes. A window closes
//! only on its own looper, at the revision the act saw
//! ([`ToWindow::CloseIf`]).
//!
//! The act has no windows of its own. Each call takes what a window or
//! the question said and gives back what to do ([`Do`]), which the app
//! carries out with its own messages. Every word to a window carries the
//! act's [`Turn`], and a word from a turn that is over changes nothing.
//!
//! A window with work under way that ends by itself (an export, a draft
//! being saved) is never listed ([`Count::finishing`]). The act closes
//! nothing until that work has gone through ([`Act::finished`]): work
//! that fails ends the act with nothing more closed, the question
//! cancelled or its run stopped, and that window, saying why itself,
//! brought forward.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use olo_interface::{WindowHandle, WindowId};

use crate::widgets::{Leaving, Report, SaveAllAnswer, SaveAllEvent, SaveAllQuestion};

pub mod receipt;
#[cfg(test)]
mod tests;

/// Which act and which of its rounds a word is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    act: u64,
    round: u64,
}

/// A window's answer to a count ([`ToWindow::Count`]).
#[derive(Debug, Clone)]
pub struct Count<T, R> {
    /// What the window is at: a window changed, saved or showing another
    /// file since is at another.
    pub token: T,
    /// It has unsaved changes.
    pub unsaved: bool,
    /// Its own question or a panel of its own about its changes is up:
    /// put away, as cancelled, when the question about several lists it.
    pub asking: bool,
    /// Work under way that ends by itself (a video being exported, a
    /// draft being saved): never listed. The window tells the act when
    /// it ends ([`Act::finished`]), and nothing closes until it has.
    pub finishing: bool,
    /// What its row needs: its name, and where it goes as it is now.
    pub row: R,
}

/// What a document's own question, asked for the act, came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneWord {
    /// Saved: the act counts again.
    Saved,
    /// Don’t Save, at the revision it was asked at.
    DontSave,
    /// Don’t Save, given after the document changed: the act counts
    /// again and asks about every window as it is now.
    Changed,
    /// Cancelled, its save failed or its Save panel was cancelled: the
    /// act ends.
    Ended,
}

/// What the act asks of a window.
pub enum ToWindow<T, P> {
    /// Answer with a count ([`Act::counted`]), once it is idle.
    Count(Turn),
    /// The act's one unsaved document: its own question, in the act's
    /// words, answered with [`Act::one`]. Saved or busy since the count:
    /// [`OneWord::Saved`], and the act counts again.
    AskOne(Turn, Leaving),
    /// Its own question or panel put away, as cancelled.
    PutAway,
    /// Its question for the act brought forward: the act was asked for
    /// again.
    Forward,
    /// Its row's turn, with the plan the question was settled with: saved
    /// where the plan says, or left ([`Report::left`]) when it goes
    /// elsewhere now, has nothing unsaved or is busy.
    Save(Turn, Report, P),
    /// Closed at `token`: with its changes when `discard`, else only while
    /// it has none. A window at another token stays and says so
    /// ([`Act::kept`]). One with work under way that ends by itself closes
    /// when it is done.
    CloseIf { turn: Turn, token: T, discard: bool },
    /// The act's closing round waits for this window's work under way
    /// ([`Count::finishing`]): it may say so where it shows that work.
    /// Nothing is answered.
    Waits(Turn),
}

/// What the app does for the act.
pub enum Do<T, R, P> {
    /// Tell window `.0` this.
    Tell(u64, ToWindow<T, P>),
    /// Two or more to ask about, in the app's order. The app settles each
    /// row's name (on a worker, where that reads the disk), gives the act
    /// its plans ([`Act::planned`]), opens the question with a messenger
    /// that brings its events to [`Act::event`], and hands it over
    /// ([`Act::asked`]).
    Ask { turn: Turn, leaving: Leaving, rows: Vec<(u64, R)> },
    /// Every document of the act has closed: quit (`None`, for Quit), or
    /// close the act's other windows.
    Closed(Option<Vec<WindowId>>),
    /// The act is over, with what is open left open.
    Ended,
    /// The run made these new files, by the paths they were written
    /// under: the app's notification names them.
    NewFiles(Vec<PathBuf>),
}

/// The act an app runs one of at a time ([`Act::start`]). `T` is what a
/// window is at, `R` what its row needs and `P` the plan a row is saved
/// by.
pub struct Act<T, R, P> {
    on: Option<On<T, R, P>>,
    acts: u64,
}

struct On<T, R, P> {
    serial: u64,
    round: u64,
    leaving: Leaving,
    /// Its documents still open, in the app's order.
    docs: Vec<u64>,
    /// Close All's other windows, closed once every document has. None:
    /// Quit.
    others: Option<Vec<WindowId>>,
    stage: Stage<T, R, P>,
    /// The last count the act acted on.
    shown: BTreeMap<u64, Count<T, R>>,
    /// After Don’t Save: the windows it closes with their changes, if the
    /// next count finds every window of the act as the question showed.
    discard: Option<BTreeSet<u64>>,
    /// A closing round closed nothing: the act ends if the next count
    /// finds nothing changed.
    stuck: bool,
    /// The windows counted with work under way that ends by itself: the
    /// act closes nothing until each has gone through or closed.
    busy: BTreeSet<u64>,
    /// Work it waited for failed in this window while the question was
    /// up: the act ends once the question has, and the window comes
    /// forward.
    halted: Option<u64>,
}

impl<T, R, P> On<T, R, P> {
    fn turn(&self) -> Turn {
        Turn { act: self.serial, round: self.round }
    }
}

enum Stage<T, R, P> {
    Counting {
        waiting: BTreeSet<u64>,
        counts: BTreeMap<u64, Count<T, R>>,
    },
    /// A document's own question is up.
    One {
        id: u64,
    },
    /// The app settles the names and opens the question.
    Settling,
    /// The question is up, then its failure report, until its window has
    /// gone (`SaveAllEvent::Closed`).
    Asked {
        plans: BTreeMap<u64, P>,
        question: Option<WindowHandle<SaveAllQuestion>>,
    },
    /// A closing round waits for the work under way in `busy` to go
    /// through.
    Waiting {
        discard: BTreeSet<u64>,
    },
    Closing {
        waiting: BTreeSet<u64>,
        closed: bool,
    },
}

impl<T, R, P> Default for Act<T, R, P> {
    fn default() -> Self {
        Act { on: None, acts: 0 }
    }
}

impl<T: Clone + PartialEq, R: Clone, P: Clone> Act<T, R, P> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether an act is under way.
    pub fn is_on(&self) -> bool {
        self.on.is_some()
    }

    /// Whether the act under way is a Quit.
    pub fn quitting(&self) -> bool {
        self.on.as_ref().is_some_and(|on| on.others.is_none())
    }

    /// An act over `docs` (the app's documents of it, in its order): Quit
    /// when `others` is None, else a closing whose other windows close
    /// once every document has. With an act under way, its question or
    /// the window asking for it comes forward and nothing more is done.
    pub fn start(&mut self, docs: Vec<u64>, others: Option<Vec<WindowId>>) -> Vec<Do<T, R, P>> {
        if let Some(on) = &self.on {
            return match &on.stage {
                Stage::Asked { question: Some(q), .. } => {
                    crate::raise(Some(q));
                    Vec::new()
                }
                Stage::One { id } => vec![Do::Tell(*id, ToWindow::Forward)],
                _ => Vec::new(),
            };
        }
        self.acts += 1;
        let leaving = if others.is_some() { Leaving::Closing } else { Leaving::Quitting };
        self.on = Some(On { serial: self.acts, round: 0, leaving, docs, others, stage: Stage::Settling, shown: BTreeMap::new(), discard: None, stuck: false, busy: BTreeSet::new(), halted: None });
        self.count_again()
    }

    /// The act, if `turn` is its own now.
    fn current(&mut self, turn: Turn) -> Option<&mut On<T, R, P>> {
        self.on.as_mut().filter(|on| on.turn() == turn)
    }

    /// Asks each window of the act where it is.
    fn count_again(&mut self) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        on.round += 1;
        if on.docs.is_empty() {
            return self.all_closed();
        }
        on.stage = Stage::Counting { waiting: on.docs.iter().copied().collect(), counts: BTreeMap::new() };
        let turn = on.turn();
        on.docs.iter().map(|id| Do::Tell(*id, ToWindow::Count(turn))).collect()
    }

    /// Window `id`'s count for `turn`.
    pub fn counted(&mut self, turn: Turn, id: u64, count: Count<T, R>) -> Vec<Do<T, R, P>> {
        let Some(on) = self.current(turn) else { return Vec::new() };
        let Stage::Counting { waiting, counts } = &mut on.stage else { return Vec::new() };
        waiting.remove(&id);
        counts.insert(id, count);
        if waiting.is_empty() { self.decide() } else { Vec::new() }
    }

    /// Every window has answered the count: close, ask one, or ask all.
    fn decide(&mut self) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        let Stage::Counting { counts, .. } = std::mem::replace(&mut on.stage, Stage::Settling) else { return Vec::new() };
        on.docs.retain(|id| counts.contains_key(id));
        if on.docs.is_empty() {
            return self.all_closed();
        }
        on.busy = on.docs.iter().filter(|id| counts[*id].finishing).copied().collect();
        // Whether every window of the act is where the last count found
        // it: with `busy_aside`, a window whose own work was under way then
        // is left out, since it was never listed and what changes in it
        // meanwhile is its own to save.
        let same = |busy_aside: bool| {
            on.docs.len() == on.shown.len()
                && on.docs.iter().all(|id| match (counts.get(id), on.shown.get(id)) {
                    (Some(now), Some(was)) => (busy_aside && was.finishing) || now.token == was.token,
                    _ => false,
                })
        };
        let (as_asked, unchanged) = (same(true), same(false));
        // After Don’t Save: the listed windows close with their changes
        // only when no window of the act changed since the question (else
        // it asks again).
        if let Some(discard) = on.discard.take()
            && as_asked
        {
            return self.close_round(discard);
        }
        // A closing round closed nothing and nothing changed since: the
        // act ends rather than ask the same windows again. (A window that
        // was busy and is at another token now is counted again: its work
        // went through, or it was changed meanwhile.)
        if std::mem::take(&mut on.stuck) && unchanged {
            return self.end();
        }
        on.shown = counts;
        let (turn, leaving) = (on.turn(), on.leaving);
        let listed: Vec<u64> = on.docs.iter().filter(|id| on.shown[*id].unsaved && !on.shown[*id].finishing).copied().collect();
        match listed.as_slice() {
            [] => self.close_round(BTreeSet::new()),
            [one] => {
                on.stage = Stage::One { id: *one };
                vec![Do::Tell(*one, ToWindow::AskOne(turn, leaving))]
            }
            several => {
                // A listed window's own question or panel is put away
                // first, as cancelled.
                let mut said: Vec<Do<T, R, P>> = several.iter().filter(|id| on.shown[*id].asking).map(|id| Do::Tell(*id, ToWindow::PutAway)).collect();
                let rows = several.iter().map(|id| (*id, on.shown[id].row.clone())).collect();
                said.push(Do::Ask { turn, leaving, rows });
                said
            }
        }
    }

    /// Asks each window of the act to close at the revision the last
    /// count found: the ones in `discard` with their changes, the rest
    /// only while they have none.
    fn close_round(&mut self, discard: BTreeSet<u64>) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        // (Its last window closed by itself while the act waited for it.)
        if on.docs.is_empty() {
            return self.all_closed();
        }
        if !on.busy.is_empty() {
            on.stage = Stage::Waiting { discard };
            let turn = on.turn();
            return on.busy.iter().map(|id| Do::Tell(*id, ToWindow::Waits(turn))).collect();
        }
        on.stage = Stage::Closing { waiting: on.docs.iter().copied().collect(), closed: false };
        let turn = on.turn();
        on.docs.iter().map(|id| Do::Tell(*id, ToWindow::CloseIf { turn, token: on.shown[id].token.clone(), discard: discard.contains(id) })).collect()
    }

    /// Window `id` stayed open when the act asked it to close: it changed
    /// since, and the act counts again. With `halt`, its work under way
    /// failed and it says why itself: the act ends.
    pub fn kept(&mut self, turn: Turn, id: u64, halt: bool) -> Vec<Do<T, R, P>> {
        let Some(on) = self.current(turn) else { return Vec::new() };
        let Stage::Closing { waiting, .. } = &mut on.stage else { return Vec::new() };
        if halt {
            return self.halt(id);
        }
        waiting.remove(&id);
        if waiting.is_empty() { self.closing_done() } else { Vec::new() }
    }

    fn closing_done(&mut self) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        let Stage::Closing { closed, .. } = on.stage else { return Vec::new() };
        on.stuck = !closed;
        self.count_again()
    }

    /// Window `id`'s work under way ([`Count::finishing`]) has ended,
    /// gone through when `ok`. Once nothing the act waits for is under
    /// way, its closing round goes on. Work that failed ends the act with
    /// nothing more closed: the question is cancelled, or its run stopped
    /// after the save under way, and the window comes forward to say why.
    /// A window the act isn't waiting for changes nothing.
    pub fn finished(&mut self, id: u64, ok: bool) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        let turn = on.turn();
        // (Counted as busy in a count not yet decided: its count, of a
        // window still at work, is no longer what it is. Gone through, it
        // is counted again, or the act would wait for work already done.)
        if let Stage::Counting { waiting, counts } = &mut on.stage
            && counts.get(&id).is_some_and(|c| c.finishing)
        {
            if !ok {
                return self.halt(id);
            }
            counts.remove(&id);
            waiting.insert(id);
            return vec![Do::Tell(id, ToWindow::Count(turn))];
        }
        if !on.busy.remove(&id) {
            return Vec::new();
        }
        if !ok {
            return self.halt(id);
        }
        self.busy_ended()
    }

    /// The work the act waited for has all ended: a closing round held
    /// for it goes on.
    fn busy_ended(&mut self) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        if !on.busy.is_empty() {
            return Vec::new();
        }
        match std::mem::replace(&mut on.stage, Stage::Settling) {
            Stage::Waiting { discard } => self.close_round(discard),
            stage => {
                on.stage = stage;
                Vec::new()
            }
        }
    }

    /// Work the act waited for failed in window `id`: the act ends with
    /// nothing more closed, once the question has (cancelled, or its run
    /// stopped), and `id` comes forward.
    fn halt(&mut self, id: u64) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        match &on.stage {
            Stage::Asked { question: Some(question), .. } => {
                on.halted = Some(id);
                crate::widgets::halt_save_all(question);
                Vec::new()
            }
            // (The question not open yet: it is closed as it opens.)
            Stage::One { id: one } => {
                let mut said = vec![Do::Tell(*one, ToWindow::PutAway)];
                said.extend(self.end());
                said.push(Do::Tell(id, ToWindow::Forward));
                said
            }
            _ => {
                let mut said = self.end();
                said.push(Do::Tell(id, ToWindow::Forward));
                said
            }
        }
    }

    /// The act given up, as what it was for failed elsewhere (a reply Mail
    /// was sending as it quit): a question up ends as its Cancel or Stop
    /// ends it ([`crate::widgets::halt_save_all`]; a failure report stays
    /// to be read), a window's own question is put away, and the act
    /// ends, so later words of its turn are dropped. Nothing comes
    /// forward: the app says why itself.
    pub fn cancel(&mut self) -> Vec<Do<T, R, P>> {
        let Some(on) = &self.on else { return Vec::new() };
        let mut said = Vec::new();
        match &on.stage {
            Stage::Asked { question: Some(question), .. } => crate::widgets::halt_save_all(question),
            Stage::One { id } => said.push(Do::Tell(*id, ToWindow::PutAway)),
            _ => {}
        }
        said.extend(self.end());
        said
    }

    /// The act ends after a halt: the window whose work failed comes
    /// forward.
    fn end_halted(&mut self, id: u64) -> Vec<Do<T, R, P>> {
        let mut said = self.end();
        said.push(Do::Tell(id, ToWindow::Forward));
        said
    }

    /// Window `id` has gone: out of the act.
    pub fn closed(&mut self, id: u64) -> Vec<Do<T, R, P>> {
        let Some(on) = &mut self.on else { return Vec::new() };
        if !on.docs.contains(&id) {
            return Vec::new();
        }
        on.docs.retain(|d| *d != id);
        if on.busy.remove(&id) && on.busy.is_empty() && matches!(on.stage, Stage::Waiting { .. }) {
            return self.busy_ended();
        }
        match &mut on.stage {
            Stage::Counting { waiting, counts } => {
                waiting.remove(&id);
                counts.remove(&id);
                if waiting.is_empty() { self.decide() } else { Vec::new() }
            }
            Stage::Closing { waiting, closed } => {
                waiting.remove(&id);
                *closed = true;
                if waiting.is_empty() { self.closing_done() } else { Vec::new() }
            }
            Stage::One { id: one } if *one == id => self.count_again(),
            // (Its row's report goes with it and says it was left; the
            // count after the question finds it gone.)
            Stage::One { .. } | Stage::Settling | Stage::Asked { .. } | Stage::Waiting { .. } => Vec::new(),
        }
    }

    /// Every document of the act has closed.
    fn all_closed(&mut self) -> Vec<Do<T, R, P>> {
        match self.on.take() {
            Some(on) => vec![Do::Closed(on.others)],
            None => Vec::new(),
        }
    }

    /// The act ends with what is open left open.
    fn end(&mut self) -> Vec<Do<T, R, P>> {
        match self.on.take() {
            Some(_) => vec![Do::Ended],
            None => Vec::new(),
        }
    }

    /// What the one document's own question came to.
    pub fn one(&mut self, turn: Turn, id: u64, word: OneWord) -> Vec<Do<T, R, P>> {
        let Some(on) = self.current(turn) else { return Vec::new() };
        if !matches!(on.stage, Stage::One { id: one } if one == id) {
            return Vec::new();
        }
        match word {
            OneWord::Saved | OneWord::Changed => self.count_again(),
            OneWord::DontSave => {
                on.discard = Some(BTreeSet::from([id]));
                self.count_again()
            }
            OneWord::Ended => self.end(),
        }
    }

    /// The question's rows as they were settled, before it opens: what
    /// each row is saved by.
    pub fn planned(&mut self, turn: Turn, plans: BTreeMap<u64, P>) {
        if let Some(on) = self.current(turn)
            && matches!(on.stage, Stage::Settling)
        {
            on.stage = Stage::Asked { plans, question: None };
        }
    }

    /// The question is open. For an act that is over, it is closed again,
    /// and its answer changes nothing.
    pub fn asked(&mut self, turn: Turn, question: WindowHandle<SaveAllQuestion>) {
        match self.current(turn).map(|on| &mut on.stage) {
            Some(Stage::Asked { question: kept, .. }) => *kept = Some(question),
            _ => question.close(),
        }
    }

    /// What the question for `turn` told the app.
    pub fn event(&mut self, turn: Turn, event: SaveAllEvent) -> Vec<Do<T, R, P>> {
        // (A report for an act or a round no longer current is dropped,
        // and says it was left.)
        let Some(on) = self.current(turn) else { return Vec::new() };
        match event {
            SaveAllEvent::Save(report) => {
                let Stage::Asked { plans, .. } = &on.stage else { return Vec::new() };
                let id = report.id();
                match plans.get(&id).cloned() {
                    Some(plan) => vec![Do::Tell(id, ToWindow::Save(turn, report, plan))],
                    None => Vec::new(),
                }
            }
            SaveAllEvent::Done(answer) => {
                let mut said = Vec::new();
                if !answer.new_files().is_empty() {
                    said.push(Do::NewFiles(answer.new_files().to_vec()));
                }
                // (Halted: whatever the answer, nothing more closes. A
                // failure report stays to be read first.)
                if let Some(id) = on.halted
                    && !matches!(answer, SaveAllAnswer::Failed { .. })
                {
                    said.extend(self.end_halted(id));
                    return said;
                }
                match answer {
                    SaveAllAnswer::Cancelled | SaveAllAnswer::Stopped { .. } => said.extend(self.end()),
                    // (Its report is up: the act is its until it is read.)
                    SaveAllAnswer::Failed { .. } => {}
                    SaveAllAnswer::DontSave => {
                        if let Stage::Asked { plans, .. } = &on.stage {
                            on.discard = Some(plans.keys().copied().collect());
                        }
                        said.extend(self.count_again());
                    }
                    SaveAllAnswer::Saved { .. } => said.extend(self.count_again()),
                }
                said
            }
            // The question's window has gone with the act still on it: its
            // failure report was read, or it never opened.
            SaveAllEvent::Closed => match (&on.stage, on.halted) {
                (Stage::Asked { .. }, Some(id)) => self.end_halted(id),
                (Stage::Asked { .. }, None) => self.end(),
                _ => Vec::new(),
            },
        }
    }
}
