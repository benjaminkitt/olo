//! Save All (stage 1b): Quit and Close All as one act on the app's looper.
//!
//! The hub counts the act's windows (each answers on its own looper,
//! from its own fields, with no disk), then closes them, asks the one
//! unsaved document's own question, or opens the kit's question for two
//! or more. Every message names the act and its round, so a word from an
//! act or a count that is over changes nothing. A window closes only on
//! its own looper, at the revision the answer covered (`DocMsg::CloseIf`).
//!
//! A row of the question is saved by its window: where it goes is worked
//! out again at its turn, written on a worker (`saving::row`), and its
//! report ended on the window's looper once the window took the outcome.
//! New files are named in a receipt the notification's Show in Tracker
//! names (`--show-saved=RECEIPT`), which reveals only files StyledEdit
//! wrote, still as it wrote them.
//!
//! Log Out, Restart and Shut Down ask through the same act
//! (`Hub::session_event`), which closes nothing: once every window is
//! saved or the person said Don’t Save for it at the revision it is at,
//! StyledEdit agrees, and each window watches for a change after that,
//! which withdraws the agreement (`DocMsg::Watch`).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering, mpsc},
    time::Duration,
};

use olo_kit::{
    Cx, LooperHandle, Messenger, SessionEndEvent, SessionEnding, WindowHandle, WindowId,
    files::Identity,
    notify::{NoteEvent, NoteId, Notifier},
    save_folder::{self, SaveFolder, UntitledWords},
    widgets::{Goes, Kind, Leaving, Report, SaveAll, SaveAllAnswer, SaveAllEvent, SaveAllQuestion, Unsaved, UnsavedDoc, ask_to_save, ask_to_save_all},
};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
};

use crate::{CloseIf, DocMsg, DocView, Hub, Stamp, ToHub, Work, doc, entry, file_name, lock, saving, to_hub};

/// StyledEdit's desktop entry: its folder for new documents is kept
/// under it, and its notifications come from it. (A test reads no
/// settings and sends no notice.)
#[cfg_attr(test, allow(dead_code))]
pub const ENTRY: &str = "olo-styled-edit";

/// How long a StyledEdit about to quit waits for its notice to be
/// written and sent, and one started for Show in Tracker alone waits for
/// Tracker, at most: a receipt folder or a folder's name read from a
/// share that stopped answering never holds it open for longer.
#[cfg(not(test))]
const NOTICE_WITHIN: Duration = Duration::from_secs(5);
/// (A test holds the notice for as long as it needs, up to its hang
/// guard.)
#[cfg(test)]
const NOTICE_WITHIN: Duration = Duration::from_secs(75);

/// How many receipts are kept: the oldest go past this.
const RECEIPTS_KEPT: usize = 200;

/// The most a receipt is read: far more than a run of any size writes.
const RECEIPT_BYTES: u64 = 1 << 20;

/// What a window is at, as a question or a count saw it: a window
/// changed, saved, reverted or saved elsewhere since is at another.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Token {
    documents: u64,
    generation: u64,
    saves: u64,
    path: Option<PathBuf>,
    pub(crate) unsaved: bool,
}

/// The alert a saved row's window owes about a header and footer its
/// file couldn't keep: the file's name, and whether a part too long for
/// any file was why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PageAlert {
    pub(crate) name: String,
    pub(crate) too_long: bool,
}

/// Where a window's document goes in Save All, worked out from its
/// fields alone: the question's row, and the row's check at its turn.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Dest {
    /// Its own file (the in-place rule).
    InPlace { path: PathBuf, rich: bool },
    /// A new file beside `original` (its own file, or the file a copy
    /// came from, which it never replaces): `base`, or Tracker's next
    /// number on its stem.
    Beside { original: PathBuf, base: PathBuf, rich: bool },
    /// A new document's file, in the folder for new documents, named in
    /// the words its window opened with.
    NewFile { number: usize, ending: &'static str, rich: bool, words: UntitledWords },
}

impl Dest {
    fn rich(&self) -> bool {
        match self {
            Dest::InPlace { rich, .. } | Dest::Beside { rich, .. } | Dest::NewFile { rich, .. } => *rich,
        }
    }
}

/// A window's answer to a count.
#[derive(Debug, Clone)]
pub(crate) struct Count {
    pub(crate) token: Token,
    /// Its name as its tab shows it.
    name: String,
    dest: Dest,
    /// Its file's entry, its links followed, where known (a copy's, the
    /// file it was read from): never another row's name.
    entry: Option<PathBuf>,
    /// Its own question or a Save panel is up.
    busy: bool,
    /// It has the alert about a header and footer that weren't kept to
    /// show (E5).
    page_alert: bool,
}

/// A name a row was given or an original keeps: its real folder, and
/// its name in lower case.
type Promised = (PathBuf, String);

/// A row as the question settled it.
#[derive(Debug, Clone)]
pub(crate) struct RowPlan {
    dest: Dest,
    /// Where it goes: the name the row shows.
    to: PathBuf,
    /// An untitled row's number in that name.
    number: Option<usize>,
    /// The other open windows' numbers.
    open: BTreeSet<usize>,
    /// Every name the question gave or keeps, with the row it was given
    /// to (None: an original).
    promised: Arc<Vec<(Promised, Option<u64>)>>,
}

/// What a document's own question, asked for the act, came to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OneWord {
    /// Saved: the act counts again.
    Saved,
    /// Don't Save, at the revision it was asked at.
    DontSave,
    /// Don't Save, given after the document changed: the act counts
    /// again, and asks about every window as it is now (E14).
    Changed,
    /// Cancelled, its save failed or its Save panel was cancelled: the
    /// act ends.
    Ended,
}

/// How a row's write ended, as the worker gives it to the window.
pub(crate) enum RowEnd {
    Saved {
        at: PathBuf,
        written: doc::Written,
        stamp: Stamp,
    },
    /// The line under the row, worded on the worker, and the new file
    /// under the window's own entry, its folder not synced, if any.
    Failed {
        reason: String,
        put: Option<(PathBuf, Identity, Stamp)>,
    },
    Left,
}

/// One act: a Quit, or a Close All.
pub(crate) struct Act {
    serial: u64,
    round: u64,
    leaving: Leaving,
    /// Its documents still open, in the hub's order.
    docs: Vec<u64>,
    /// Close All's other windows, asked to close once every document has
    /// closed. None: Quit.
    others: Option<Vec<WindowId>>,
    stage: Stage,
    /// The last count the act acted on.
    shown: BTreeMap<u64, Count>,
    /// After Don't Save: the windows it closes without saving, if the
    /// next count finds every window of the act as the question showed.
    discard: Option<BTreeSet<u64>>,
    /// A closing round closed nothing: the act ends if the next count
    /// finds nothing changed.
    stuck: bool,
    /// The new files the run wrote, and what each is.
    written: Vec<(PathBuf, Identity)>,
    /// File operation alerts shown during this Quit stay open to be read.
    file_alerts: Vec<WindowId>,
    /// For Log Out, Restart or Shut Down: nothing closes, and the
    /// session is answered.
    session: Option<SessionEnding>,
    /// For the session: the windows the person said Don’t Save for, at
    /// the revision they said it.
    dropped: BTreeMap<u64, Token>,
    /// For the session: it said it asks the person.
    said_asking: bool,
    /// For the session: refused at a failed save. Its report stays up
    /// when the session's end is cancelled, and the act ends once the
    /// report is read.
    refused: bool,
}

enum Stage {
    Counting {
        waiting: BTreeSet<u64>,
        counts: BTreeMap<u64, Count>,
    },
    /// A document's own question is up.
    One {
        id: u64,
    },
    /// A worker settles the names and opens the question.
    Settling,
    /// The question is up, then its failure report, until its window
    /// has gone (`SaveAllEvent::Closed`).
    Asked {
        plans: BTreeMap<u64, RowPlan>,
        question: Option<WindowHandle<SaveAllQuestion>>,
    },
    Closing {
        waiting: BTreeSet<u64>,
        closed: bool,
    },
    /// For the session: every window may end where `at` says, and each
    /// in `waiting` is still to say it is there (`Hub::watching`).
    Confirming {
        waiting: BTreeSet<u64>,
        at: BTreeMap<u64, Token>,
    },
}

/// Where new documents go, as last read, and the untitled numbers taken
/// there in the language it was read in.
pub(crate) struct Folder {
    pub(crate) dir: PathBuf,
    pub(crate) language: &'static str,
    taken: BTreeSet<usize>,
}

impl Default for Folder {
    fn default() -> Folder {
        // (Until the first read answers: Home, which needs no disk.)
        Folder { dir: crate::home(), language: "", taken: BTreeSet::new() }
    }
}

/// A read of the folder for new documents.
pub(crate) struct FolderRead {
    chosen: Option<PathBuf>,
    folder: SaveFolder,
    pub(crate) language: &'static str,
    taken: BTreeSet<usize>,
}

/// A run whose act gave way to the session's while its question was up
/// (`Hub::cancel_act`): the files it writes until its question ends, for
/// the notice then.
pub(crate) struct HaltedRun {
    serial: u64,
    round: u64,
    written: Vec<(PathBuf, Identity)>,
}

/// The hub's part of Save All.
#[derive(Default)]
pub(crate) struct HubSaveAll {
    act: Option<Act>,
    acts: u64,
    /// The app's looper, for the question's messenger.
    pub(crate) looper: Option<LooperHandle>,
    /// The folder chosen in Preferences, as last heard. None: not heard.
    chosen: Option<Option<PathBuf>>,
    reading: bool,
    read_again: bool,
    notes: Option<Notifier>,
    /// Notes shown with the receipts they reveal.
    noted: Vec<(NoteId, String)>,
    /// The session's end StyledEdit agreed to, and where each window
    /// was then.
    agreed: Option<(SessionEnding, BTreeMap<u64, Token>)>,
    /// Runs halted for the session's act, until each question ends.
    halted: Vec<HaltedRun>,
}

impl Hub {
    /// Serves Save All in the program `app` runs: Deskbar's Quit and
    /// Close All come to the hub as acts, the question's answers reach it
    /// on the app's looper, and the folder for new documents is read now
    /// and whenever Preferences changes it.
    pub(crate) fn serve(&mut self, app: &mut olo_kit::AppCx) {
        self.save_all.looper = Some(app.looper().handle());
        olo_kit::on_quit_requested(app, |_| to_hub(ToHub::Quit));
        olo_kit::on_close_all_requested(app, |_, ids| to_hub(ToHub::CloseAll(ids)));
        olo_kit::on_session_ending(app, |_, event| to_hub(ToHub::Session(event)));
        // (A test reads no settings of the person's session.)
        #[cfg(not(test))]
        {
            let last = Mutex::new(None);
            olo_kit::settings::watch(move |settings| {
                let now = (save_folder::chosen(&settings, ENTRY), settings.language.clone());
                let mut last = lock(&last);
                if last.as_ref() != Some(&now) {
                    *last = Some(now.clone());
                    to_hub(ToHub::FolderChosen(now.0));
                }
            });
        }
        self.refresh_folder();
    }

    /// Quit: one act for every document.
    pub(crate) fn quit(&mut self) {
        self.start_act(None);
    }

    /// Deskbar's Close All for `ids`: one act for the documents among
    /// them; the rest close once every document has.
    pub(crate) fn close_all(&mut self, ids: Vec<WindowId>) {
        self.start_act(Some(ids));
    }

    fn start_act(&mut self, close_all: Option<Vec<WindowId>>) {
        self.docs.retain(|d| d.window.is_open());
        // One act at a time: the question, report or Save panel that is
        // up comes forward, and the new act is dropped (E9). (A question
        // whose window has gone ends its act as its `Closed` comes, after
        // all it told the app: a run that finished is never dropped.)
        if let Some(act) = &self.save_all.act {
            match &act.stage {
                Stage::Asked { question: Some(q), .. } => {
                    olo_kit::raise(Some(q));
                }
                Stage::One { id } => {
                    if let Some(d) = self.docs.iter().find(|d| d.id == *id) {
                        d.window.messenger().send(DocMsg::Forward);
                    }
                }
                _ => {}
            }
            return;
        }
        let (docs, others): (Vec<u64>, _) = match close_all {
            None => (self.docs.iter().map(|d| d.id).collect(), None),
            Some(ids) => {
                let docs = self.docs.iter().filter(|d| ids.contains(&d.window.id())).map(|d| d.id).collect();
                let others = ids.into_iter().filter(|id| !self.docs.iter().any(|d| d.window.id() == *id)).collect();
                (docs, Some(others))
            }
        };
        let leaving = if others.is_some() { Leaving::Closing } else { Leaving::Quitting };
        self.save_all.acts += 1;
        let serial = self.save_all.acts;
        if others.is_none() {
            self.shared.quitting.store(serial, Ordering::Release);
        }
        self.save_all.act = Some(Act {
            serial,
            round: 0,
            leaving,
            docs,
            others,
            stage: Stage::Settling,
            shown: BTreeMap::new(),
            discard: None,
            stuck: false,
            written: Vec::new(),
            file_alerts: Vec::new(),
            session: None,
            dropped: BTreeMap::new(),
            said_asking: false,
            refused: false,
        });
        self.count_again();
    }

    /// Log Out, Restart or Shut Down asks, or its act stopped.
    pub(crate) fn session_event(&mut self, event: SessionEndEvent) {
        match event {
            SessionEndEvent::Ending { serial, why } => self.start_session(SessionEnding::new(serial, why)),
            SessionEndEvent::Cancelled { serial } => self.session_cancelled(serial),
        }
    }

    /// The session's turn: an act over every document that closes
    /// nothing. An act of StyledEdit's own gives way to it, its question
    /// put away as cancelled. Asked again after agreeing (the session's
    /// last check), StyledEdit agrees at once if every window is where it
    /// agreed, and asks again if one isn't.
    fn start_session(&mut self, ending: SessionEnding) {
        self.docs.retain(|d| d.window.is_open());
        if let Some(act) = &mut self.save_all.act {
            if act.session == Some(ending) {
                return;
            }
            // (Its own end said as the act it is, not as the session's.)
            act.session = None;
            self.cancel_act();
        }
        if self.save_all.agreed.as_ref().is_some_and(|(e, _)| e.serial() != ending.serial()) {
            self.unwatch();
        }
        self.save_all.acts += 1;
        let serial = self.save_all.acts;
        let docs = self.docs.iter().map(|d| d.id).collect();
        self.save_all.act = Some(Act {
            serial,
            round: 0,
            leaving: ending.why().into(),
            docs,
            others: None,
            stage: Stage::Settling,
            shown: BTreeMap::new(),
            discard: None,
            stuck: false,
            written: Vec::new(),
            file_alerts: Vec::new(),
            session: Some(ending),
            dropped: BTreeMap::new(),
            said_asking: false,
            refused: false,
        });
        self.count_again();
    }

    /// The session's act `serial` stopped (the person cancelled, another
    /// program refused): nothing ends, and the act for it, if one is
    /// under way, ends with its question put away as cancelled.
    fn session_cancelled(&mut self, serial: u32) {
        if self.save_all.agreed.as_ref().is_some_and(|(e, _)| e.serial() == serial) {
            self.unwatch();
        }
        if let Some(a) = &mut self.save_all.act
            && a.session.is_some_and(|e| e.serial() == serial)
            && !a.refused
        {
            // (The session knows: nothing is answered.)
            a.session = None;
            self.cancel_act();
        }
    }

    /// Window `id` changed after StyledEdit agreed to end the session:
    /// the agreement is withdrawn, and what the person said Don’t Save
    /// for is forgotten. The session asks again.
    pub(crate) fn withdrew(&mut self, id: u64) {
        // (Changed as StyledEdit was about to agree: counted again.)
        if self.save_all.act.as_ref().is_some_and(|a| matches!(&a.stage, Stage::Confirming { at, .. } if at.contains_key(&id))) {
            return self.count_after_confirming();
        }
        if !self.save_all.agreed.as_ref().is_some_and(|(_, at)| at.contains_key(&id)) {
            return;
        }
        let ending = self.save_all.agreed.as_ref().map(|(e, _)| *e);
        self.unwatch();
        if let Some(ending) = ending {
            ending.withdraw();
            #[cfg(test)]
            tests_seam::ended("withdrew");
        }
    }

    /// Window `id` opened. While the session's end asks, it joins the act
    /// and is counted with the rest before StyledEdit agrees; after
    /// StyledEdit agreed, the agreement is withdrawn, and the session asks
    /// again.
    pub(crate) fn act_opened(&mut self, id: u64) {
        if let Some(a) = self.save_all.act.as_mut().filter(|a| a.session.is_some() && !a.docs.contains(&id)) {
            a.docs.push(id);
            let (act, round) = (a.serial, a.round);
            match &mut a.stage {
                Stage::Counting { waiting, .. } => {
                    waiting.insert(id);
                    self.tell(id, DocMsg::Count { act, round });
                }
                Stage::Confirming { .. } => self.count_after_confirming(),
                // (Counted with the rest at the act's next count.)
                _ => {}
            }
            return;
        }
        let Some(ending) = self.save_all.agreed.as_ref().map(|(e, _)| *e) else { return };
        self.unwatch();
        ending.withdraw();
        #[cfg(test)]
        tests_seam::ended("withdrew");
    }

    /// A window wasn't where its count found it as StyledEdit was about
    /// to agree: the ones asked to watch stop, and the act counts again.
    fn count_after_confirming(&mut self) {
        let Some(a) = &mut self.save_all.act else { return };
        let Stage::Confirming { at, .. } = std::mem::replace(&mut a.stage, Stage::Settling) else { return };
        for id in at.into_keys() {
            self.tell(id, DocMsg::Watch(None));
        }
        self.count_again();
    }

    /// Window `id`'s answer to its watch of act `act`'s round `round`:
    /// `still` where its count found it. StyledEdit agrees once every
    /// window of the act is; else it counts again.
    pub(crate) fn watching(&mut self, act: u64, round: u64, id: u64, still: bool) {
        let Some(a) = self.current(act, round) else { return };
        let Stage::Confirming { waiting, .. } = &mut a.stage else { return };
        if !still {
            return self.count_after_confirming();
        }
        waiting.remove(&id);
        if !waiting.is_empty() {
            return;
        }
        let Stage::Confirming { at, .. } = std::mem::replace(&mut a.stage, Stage::Settling) else { return };
        self.agree(at);
    }

    /// Every window may end where `at` says: each is asked to watch from
    /// there and to say whether it still is, before StyledEdit agrees.
    fn confirm(&mut self, at: BTreeMap<u64, Token>) {
        if at.is_empty() {
            return self.agree(at);
        }
        let Some(a) = &mut self.save_all.act else { return };
        let (act, round) = (a.serial, a.round);
        a.stage = Stage::Confirming { waiting: at.keys().copied().collect(), at: at.clone() };
        for (id, token) in at {
            self.tell(id, DocMsg::Watch(Some((act, round, token))));
        }
    }

    /// The agreement forgotten, and its windows no longer watched.
    fn unwatch(&mut self) {
        let Some((_, at)) = self.save_all.agreed.take() else { return };
        for id in at.into_keys() {
            self.tell(id, DocMsg::Watch(None));
        }
    }

    /// StyledEdit agrees to end the session, with each window where `at`
    /// says, each watching from there (`confirm`).
    fn agree(&mut self, at: BTreeMap<u64, Token>) {
        let Some(a) = self.take_act() else { return };
        let Some(ending) = a.session else { return };
        self.save_all.agreed = Some((ending, at));
        ending.agree();
        self.refresh_folder();
        #[cfg(test)]
        tests_seam::ended("agreed");
    }

    /// The act given up for the session's: a question up ends as its
    /// Cancel or Stop ends it (a failure report stays to be read), a
    /// window's own question is put away, and the act ends. What the
    /// question's run has written and writes until it ends is kept for
    /// its notice (`HaltedRun`), also while the hub hasn't its handle yet
    /// (it may be saving rows already; `asked` halts it as it comes).
    fn cancel_act(&mut self) {
        let Some(a) = &mut self.save_all.act else { return };
        match &a.stage {
            Stage::Asked { question, .. } => {
                if let Some(question) = question {
                    olo_kit::widgets::halt_save_all(question);
                }
                let run = HaltedRun { serial: a.serial, round: a.round, written: std::mem::take(&mut a.written) };
                self.save_all.halted.push(run);
            }
            &Stage::One { id } => self.tell(id, DocMsg::PutAway),
            _ => {}
        }
        self.end_act();
    }

    /// Every window has answered the count, for the session's end:
    /// StyledEdit agrees when each window has nothing unsaved, or its
    /// changes were given up at the revision it is at, or it is where
    /// StyledEdit agreed before; and else asks about the ones with
    /// unsaved changes.
    fn decide_session(&mut self, counts: BTreeMap<u64, Count>) {
        let session = self.save_all.act.as_ref().and_then(|a| a.session);
        let agreed = self.save_all.agreed.as_ref().filter(|(e, _)| session == Some(*e)).map(|(_, at)| at.clone());
        let Some(a) = &mut self.save_all.act else { return };
        a.discard = None;
        a.stuck = false;
        let ends = |id: &u64| {
            let c = &counts[id];
            !c.token.unsaved || a.dropped.get(id) == Some(&c.token) || agreed.as_ref().and_then(|at| at.get(id)) == Some(&c.token)
        };
        if a.docs.iter().all(ends) {
            let at = counts.into_iter().map(|(id, c)| (id, c.token)).collect();
            return self.confirm(at);
        }
        // (Not where it agreed: what the person said Don’t Save for is
        // asked again.)
        self.unwatch();
        let Some(a) = &mut self.save_all.act else { return };
        let listed: Vec<u64> = a.docs.iter().filter(|id| counts[*id].token.unsaved && a.dropped.get(*id) != Some(&counts[*id].token)).copied().collect();
        a.shown = counts;
        let (serial, round, leaving) = (a.serial, a.round, a.leaving);
        let asking = !listed.is_empty() && !std::mem::replace(&mut a.said_asking, true);
        match listed.as_slice() {
            [] => {}
            [one] => {
                let one = *one;
                a.stage = Stage::One { id: one };
                self.tell(one, DocMsg::AskOne { act: serial, round, leaving });
            }
            several => self.settle(several.to_vec()),
        }
        if let Some(ending) = session.filter(|_| asking) {
            ending.asking();
        }
    }

    fn take_act(&mut self) -> Option<Act> {
        let act = self.save_all.act.take()?;
        if act.others.is_none() {
            self.shared.quitting.store(0, Ordering::Release);
        }
        Some(act)
    }

    /// The act, if `act` and `round` are its own now.
    fn current(&mut self, act: u64, round: u64) -> Option<&mut Act> {
        self.save_all.act.as_mut().filter(|a| a.serial == act && a.round == round)
    }

    /// Asks each window of the act where it is.
    fn count_again(&mut self) {
        let Hub { save_all, docs, .. } = self;
        let Some(a) = &mut save_all.act else { return };
        a.round += 1;
        a.docs.retain(|id| docs.iter().any(|d| d.id == *id && d.window.is_open()));
        if a.docs.is_empty() {
            return self.act_closed();
        }
        a.stage = Stage::Counting { waiting: a.docs.iter().copied().collect(), counts: BTreeMap::new() };
        for d in docs.iter().filter(|d| a.docs.contains(&d.id)) {
            d.window.messenger().send(DocMsg::Count { act: a.serial, round: a.round });
        }
    }

    pub(crate) fn counted(&mut self, act: u64, round: u64, id: u64, count: Count) {
        let Some(a) = self.current(act, round) else { return };
        let Stage::Counting { waiting, counts } = &mut a.stage else { return };
        waiting.remove(&id);
        counts.insert(id, count);
        if waiting.is_empty() {
            self.decide();
        }
    }

    /// Every window has answered the count: close, ask one, or ask all.
    fn decide(&mut self) {
        let Some(a) = &mut self.save_all.act else { return };
        let Stage::Counting { counts, .. } = std::mem::replace(&mut a.stage, Stage::Settling) else { return };
        a.docs.retain(|id| counts.contains_key(id));
        if a.docs.is_empty() {
            return self.act_closed();
        }
        // A header and footer a row couldn't keep: nothing closes and
        // nothing more is asked. The act ends, and each such window says
        // so, the first in front (E5). The next Quit asks about the rest.
        let alerts: Vec<u64> = a.docs.iter().filter(|id| counts[*id].page_alert).copied().collect();
        if let Some(first) = alerts.first().copied() {
            if let Some(ending) = self.take_act().and_then(|a| a.session) {
                ending.refuse();
            }
            self.refresh_folder();
            for id in alerts.iter().rev() {
                self.tell(*id, DocMsg::ActOver { front: *id == first });
            }
            #[cfg(test)]
            tests_seam::ended("alerts");
            return;
        }
        if a.session.is_some() {
            return self.decide_session(counts);
        }
        let same = a.docs.iter().all(|id| counts.get(id).map(|c| &c.token) == a.shown.get(id).map(|c| &c.token)) && a.docs.len() == a.shown.len();
        // After Don't Save: the listed windows close without saving only
        // when no window of the act changed since the question (else it
        // asks again).
        if let Some(discard) = a.discard.take()
            && same
        {
            return self.close_round(discard);
        }
        // A closing round closed nothing and nothing changed since: the
        // act ends rather than ask the same windows again.
        if std::mem::take(&mut a.stuck) && same {
            return self.end_act();
        }
        a.shown = counts;
        let (serial, round, leaving) = (a.serial, a.round, a.leaving);
        let unsaved: Vec<u64> = a.docs.iter().filter(|id| a.shown[*id].token.unsaved).copied().collect();
        match unsaved.as_slice() {
            [] => self.close_round(BTreeSet::new()),
            [one] => {
                let one = *one;
                a.stage = Stage::One { id: one };
                self.tell(one, DocMsg::AskOne { act: serial, round, leaving });
            }
            several => self.settle(several.to_vec()),
        }
    }

    /// The question about `several` unsaved windows: their names settled
    /// on a worker, which opens it.
    fn settle(&mut self, several: Vec<u64>) {
        let Some(a) = &self.save_all.act else { return };
        let (serial, round, leaving) = (a.serial, a.round, a.leaving);
        // An unsaved window's own question or Save panel is put away
        // first, as cancelled, and the window is listed. A clean window's
        // Save As panel goes only as the window closes, so Cancel leaves
        // it as it was (E12).
        for id in several.iter().filter(|id| a.shown[*id].busy) {
            if let Some(d) = self.docs.iter().find(|d| d.id == *id) {
                d.window.messenger().send(DocMsg::PutAway);
            }
        }
        let rows: Vec<RowIn> = several.iter().map(|id| RowIn { id: *id, count: a.shown[id].clone() }).collect();
        let open: BTreeMap<u64, usize> = self.docs.iter().filter_map(|d| Some((d.id, d.untitled?))).collect();
        let settle = Settle { act: serial, round, leaving, rows, open, chosen: self.save_all.chosen.clone(), looper: self.save_all.looper.clone() };
        std::thread::spawn(move || settle.run());
    }

    fn tell(&self, id: u64, message: DocMsg) {
        if let Some(d) = self.docs.iter().find(|d| d.id == id) {
            d.window.messenger().send(message);
        }
    }

    /// Asks each window of the act to close at the revision the last
    /// count found, all in this turn: the ones in `discard` with their
    /// changes, the rest only while they have none.
    fn close_round(&mut self, discard: BTreeSet<u64>) {
        let Hub { save_all, docs, .. } = self;
        let Some(a) = &mut save_all.act else { return };
        a.stage = Stage::Closing { waiting: a.docs.iter().copied().collect(), closed: false };
        for d in docs.iter().filter(|d| a.docs.contains(&d.id)) {
            let token = a.shown[&d.id].token.clone();
            d.window.messenger().send(DocMsg::CloseIf(CloseIf { act: a.serial, round: a.round, token, discard: discard.contains(&d.id) }));
        }
    }

    pub(crate) fn kept(&mut self, act: u64, round: u64, id: u64) {
        let Some(a) = self.current(act, round) else { return };
        let Stage::Closing { waiting, .. } = &mut a.stage else { return };
        waiting.remove(&id);
        if waiting.is_empty() {
            self.closing_done();
        }
    }

    fn closing_done(&mut self) {
        let Some(a) = &mut self.save_all.act else { return };
        let Stage::Closing { closed, .. } = a.stage else { return };
        a.stuck = !closed;
        self.count_again();
    }

    /// A document's window has gone: out of the act.
    pub(crate) fn act_window_closed(&mut self, id: u64) {
        let Some(a) = &mut self.save_all.act else { return };
        if !a.docs.contains(&id) {
            return;
        }
        a.docs.retain(|d| *d != id);
        match &mut a.stage {
            Stage::Counting { waiting, counts } => {
                waiting.remove(&id);
                counts.remove(&id);
                if waiting.is_empty() {
                    self.decide();
                }
            }
            Stage::Closing { waiting, closed } => {
                waiting.remove(&id);
                *closed = true;
                if waiting.is_empty() {
                    self.closing_done();
                }
            }
            Stage::One { id: one } if *one == id => self.count_again(),
            Stage::Confirming { waiting, at } => {
                waiting.remove(&id);
                at.remove(&id);
                if waiting.is_empty()
                    && let Stage::Confirming { at, .. } = std::mem::replace(&mut a.stage, Stage::Settling)
                {
                    self.agree(at);
                }
            }
            // (Its row's report goes with it, and says it was left; the
            // count after the question finds it gone.)
            Stage::One { .. } | Stage::Settling | Stage::Asked { .. } => {}
        }
    }

    /// Every document of the act has closed.
    fn act_closed(&mut self) {
        // (For the session: none is left to ask about.)
        if self.save_all.act.as_ref().is_some_and(|a| a.session.is_some()) {
            return self.agree(BTreeMap::new());
        }
        let Some(a) = self.take_act() else { return };
        match a.others {
            // (The notice's hold, if one is out, keeps the app until it
            // has gone.)
            None if a.file_alerts.is_empty() => olo_kit::close_all_and_quit(),
            None => olo_kit::all_windows(move |cx| {
                if !a.file_alerts.contains(&cx.window_id()) {
                    cx.request_close();
                }
            }),
            Some(others) => olo_kit::request_close_windows(&others),
        }
        #[cfg(test)]
        tests_seam::ended("closed");
    }

    pub(crate) fn keep_file_alert(&mut self, act: u64, alert: WindowId) {
        if let Some(a) = &mut self.save_all.act
            && a.serial == act
            && a.others.is_none()
        {
            a.file_alerts.push(alert);
        }
    }

    /// The act ends with what is open left open (for the session's end:
    /// StyledEdit refuses). A header and footer a failed or stopped run's
    /// row couldn't keep are said now (E5).
    fn end_act(&mut self) {
        let Some(a) = self.take_act() else { return };
        // (Windows asked to watch as StyledEdit was about to agree stop.)
        if let Stage::Confirming { at, .. } = &a.stage {
            for id in at.keys() {
                self.tell(*id, DocMsg::Watch(None));
            }
        }
        if let Some(ending) = a.session
            && !a.refused
        {
            ending.refuse();
        }
        for id in &a.docs {
            self.tell(*id, DocMsg::ActOver { front: false });
        }
        self.refresh_folder();
        #[cfg(test)]
        tests_seam::ended("ended");
    }

    pub(crate) fn one(&mut self, act: u64, round: u64, id: u64, word: OneWord) {
        let Some(a) = self.current(act, round) else { return };
        if !matches!(a.stage, Stage::One { id: one } if one == id) {
            return;
        }
        match word {
            OneWord::Saved | OneWord::Changed => self.count_again(),
            // (For the session: remembered at the revision it was said
            // at, and nothing closes.)
            OneWord::DontSave => {
                if a.session.is_none() {
                    a.discard = Some(BTreeSet::from([id]));
                } else if let Some(c) = a.shown.get(&id) {
                    a.dropped.insert(id, c.token.clone());
                }
                self.count_again();
            }
            OneWord::Ended => self.end_act(),
        }
    }

    pub(crate) fn plans(&mut self, act: u64, round: u64, plans: BTreeMap<u64, RowPlan>) {
        let Some(a) = self.current(act, round) else { return };
        if matches!(a.stage, Stage::Settling) {
            a.stage = Stage::Asked { plans, question: None };
        }
    }

    pub(crate) fn asked(&mut self, act: u64, round: u64, handle: WindowHandle<SaveAllQuestion>) {
        match self.current(act, round).map(|a| &mut a.stage) {
            Some(Stage::Asked { question, .. }) => *question = Some(handle),
            // (Its act is over: the question is halted as its Cancel or
            // Stop ends it, so a run it began meanwhile still ends through
            // its answer (`halted_event`), which changes nothing else.)
            _ => olo_kit::widgets::halt_save_all(&handle),
        }
    }

    pub(crate) fn row_file(&mut self, act: u64, round: u64, path: PathBuf, identity: Identity) {
        if let Some(a) = self.current(act, round) {
            a.written.push((path, identity));
        } else if let Some(run) = self.save_all.halted.iter_mut().find(|r| (r.serial, r.round) == (act, round)) {
            run.written.push((path, identity));
        }
    }

    /// What the question of a halted run said (`HaltedRun`): the new
    /// files it made are said once it ends, and nothing else of its act
    /// is done.
    fn halted_event(&mut self, act: u64, round: u64, event: SaveAllEvent) {
        let halted = &mut self.save_all.halted;
        let Some(at) = halted.iter().position(|r| (r.serial, r.round) == (act, round)) else { return };
        match event {
            // (Its report says it was left.)
            SaveAllEvent::Save(_) => {}
            SaveAllEvent::Done(answer) => {
                let run = halted.remove(at);
                if !answer.new_files().is_empty() {
                    self.notify(answer.new_files().to_vec(), run.written);
                }
            }
            // (Gone with no answer: nothing more comes of it.)
            SaveAllEvent::Closed => drop(halted.remove(at)),
        }
    }

    pub(crate) fn save_all_event(&mut self, act: u64, round: u64, event: SaveAllEvent) {
        // (A report for an act or a round no longer current is dropped,
        // and says it was left; a halted run's question is heard for its
        // new files.)
        let Some(a) = self.current(act, round) else { return self.halted_event(act, round, event) };
        match event {
            SaveAllEvent::Save(report) => {
                let Stage::Asked { plans, .. } = &a.stage else { return };
                let Some(plan) = plans.get(&report.id()).cloned() else { return };
                let id = report.id();
                self.tell(id, DocMsg::SaveRow { act, round, report, plan: Box::new(plan) });
            }
            SaveAllEvent::Done(answer) => {
                if !answer.new_files().is_empty() {
                    let written = std::mem::take(&mut a.written);
                    self.notify(answer.new_files().to_vec(), written);
                }
                let Some(a) = self.current(act, round) else { return };
                match answer {
                    SaveAllAnswer::Cancelled | SaveAllAnswer::Stopped { .. } => self.end_act(),
                    // (Its report is up: the act is its until it is read.
                    // The session's end is refused at once: the report
                    // says it is still on.)
                    SaveAllAnswer::Failed { .. } => {
                        if let Some(ending) = a.session
                            && !a.refused
                        {
                            a.refused = true;
                            ending.refuse();
                        }
                        #[cfg(test)]
                        tests_seam::ended("reported");
                    }
                    SaveAllAnswer::DontSave => {
                        let Stage::Asked { plans, .. } = &a.stage else { return };
                        if a.session.is_none() {
                            a.discard = Some(plans.keys().copied().collect());
                        } else {
                            let dropped: Vec<(u64, Token)> = plans.keys().filter_map(|id| Some((*id, a.shown.get(id)?.token.clone()))).collect();
                            a.dropped.extend(dropped);
                        }
                        self.count_again();
                    }
                    SaveAllAnswer::Saved { .. } => {
                        self.refresh_folder();
                        self.count_again();
                    }
                }
            }
            // The question's window has gone with the act still on it: its
            // failure report was read, or it never opened.
            SaveAllEvent::Closed => {
                if matches!(a.stage, Stage::Asked { .. }) {
                    self.end_act();
                }
            }
        }
    }

    // The folder for new documents.

    /// Reads the folder for new documents and its untitled numbers again
    /// on a worker: one read out at a time, and a reply for a folder no
    /// longer chosen is dropped.
    pub(crate) fn refresh_folder(&mut self) {
        let s = &mut self.save_all;
        if s.reading {
            s.read_again = true;
            return;
        }
        s.reading = true;
        let chosen = s.chosen.clone();
        std::thread::spawn(move || {
            let chosen = chosen.unwrap_or_else(chosen_now);
            let folder = resolve(chosen.clone());
            let (language, taken) = save_folder::untitled_taken(&folder.dir);
            to_hub(ToHub::FolderRead(Box::new(FolderRead { chosen, folder, language, taken })));
        });
    }

    /// The folder chosen in Preferences changed (or the language did).
    pub(crate) fn folder_chosen(&mut self, chosen: Option<PathBuf>) {
        self.save_all.chosen = Some(chosen);
        self.refresh_folder();
    }

    pub(crate) fn folder_read(&mut self, read: FolderRead) {
        self.save_all.reading = false;
        if self.save_all.chosen.as_ref().is_none_or(|c| *c == read.chosen) {
            self.save_all.chosen = Some(read.chosen);
            #[cfg(test)]
            tests_seam::send(&tests_seam::FOLDERS, (read.folder.dir.clone(), read.language));
            *lock(&self.shared.folder) = Folder { dir: read.folder.dir, language: read.language, taken: read.taken };
            self.shared.folder_stale.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        if std::mem::take(&mut self.save_all.read_again) {
            self.refresh_folder();
        }
    }

    /// The number a new document takes: the lowest no open window has
    /// and nothing in the folder for new documents has, as last read in
    /// the language chosen now (a read in another counts as none).
    pub(crate) fn next_number(&mut self) -> usize {
        self.docs.retain(|d| d.window.is_open());
        let open: BTreeSet<usize> = self.docs.iter().filter_map(|d| d.untitled).collect();
        let folder = lock(&self.shared.folder);
        let taken = if folder.language == olo_kit::words::current().code { folder.taken.clone() } else { BTreeSet::new() };
        save_folder::free_number(&open, &taken)
    }

    // The notice, and what it shows.

    fn notifier(&mut self) -> Notifier {
        self.save_all
            .notes
            .get_or_insert_with(|| {
                #[cfg(test)]
                return Notifier::unconnected();
                #[cfg(not(test))]
                Notifier::with_events("StyledEdit", ENTRY, |e| to_hub(ToHub::Note(e)))
            })
            .clone()
    }

    /// The notice of the new files a run made, sent on a worker, with the
    /// receipt its Show in Tracker reveals. The app runs on until it is
    /// sent, for `NOTICE_WITHIN` at most.
    fn notify(&mut self, new_files: Vec<PathBuf>, written: Vec<(PathBuf, Identity)>) {
        let hold = olo_kit::expect_window();
        let notes = self.notifier();
        let (done, ended) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _ = ended.recv_timeout(NOTICE_WITHIN);
            drop(hold);
        });
        std::thread::spawn(move || {
            #[cfg(test)]
            tests_seam::wait(&tests_seam::NOTICE_HELD);
            // (No Show in Tracker when Tracker can be sent nothing of them.)
            let receipt = olo_kit::tracker::can_show(&new_files).then(|| record(&new_files, &written)).flatten();
            let mut note = save_folder::note(&new_files);
            if let Some(receipt) = &receipt {
                let arg = format!("{}{receipt}", olo_protocol::notifications::SHOW_SAVED);
                note = note.action("default", "Show in Tracker").shows([arg.clone()]).action("show", "Show in Tracker").runs("show", [arg]);
            }
            let id = notes.show(None, note.clone());
            if let Some(receipt) = &receipt {
                to_hub(ToHub::Noted(id, receipt.clone()));
            }
            // (Told once the app has it on its way.)
            #[cfg(test)]
            tests_seam::noted(&note, receipt.as_deref());
            let _ = notes.sync(NOTICE_WITHIN);
            drop(done);
        });
    }

    pub(crate) fn noted(&mut self, id: NoteId, receipt: String) {
        self.save_all.noted.push((id, receipt));
    }

    /// The notices shown while the app runs, with their receipts.
    #[cfg(test)]
    pub(crate) fn notes_shown(&self) -> Vec<(NoteId, String)> {
        self.save_all.noted.clone()
    }

    /// A click on a notice while StyledEdit runs: reveals what its
    /// receipt names, as `--show-saved` does.
    pub(crate) fn note_event(&mut self, event: NoteEvent) {
        match event {
            NoteEvent::Action { id, key, .. } if key == "default" || key == "show" => {
                if let Some((_, receipt)) = self.save_all.noted.iter().find(|(n, _)| *n == id) {
                    let receipt = receipt.clone();
                    std::thread::spawn(move || show_saved(&receipt));
                }
            }
            NoteEvent::Closed { id } => self.save_all.noted.retain(|(n, _)| *n != id),
            _ => {}
        }
    }

    /// `--show-saved=RECEIPT` (and nothing else with it): what a
    /// notice's Show in Tracker runs. Shows what the receipt names; opens
    /// and raises no document. Whether the arguments were one.
    pub(crate) fn show_saved_args(&mut self, args: &[String]) -> bool {
        if !args.iter().any(|a| a.starts_with("--show-saved")) {
            return false;
        }
        // (Held while the worker runs: a StyledEdit started for this alone
        // ends once it has gone, as one with no window does.)
        let hold = olo_kit::expect_window();
        match olo_protocol::notifications::styled_edit_receipt(args) {
            Some(receipt) => {
                let receipt = receipt.to_owned();
                let (done, ended) = mpsc::channel::<()>();
                std::thread::spawn(move || {
                    let _ = ended.recv_timeout(NOTICE_WITHIN);
                    drop(hold);
                });
                std::thread::spawn(move || {
                    show_saved(&receipt);
                    drop(done);
                });
            }
            None => drop(hold),
        }
        true
    }
}

/// The folder chosen for new documents in Preferences, asked of the
/// desktop's settings now (none in a test). On a worker.
fn chosen_now() -> Option<PathBuf> {
    #[cfg(test)]
    return None;
    #[cfg(not(test))]
    olo_kit::settings::current().and_then(|s| save_folder::chosen(&s, ENTRY))
}

/// The folder for new documents, `chosen` in Preferences or Documents.
/// Looks at the disk.
fn resolve(chosen: Option<PathBuf>) -> SaveFolder {
    match chosen {
        Some(folder) if save_folder::usable(&folder) => SaveFolder { dir: folder, missing: None },
        // (A test never reads the account's own Documents.)
        #[cfg(test)]
        missing => SaveFolder { dir: tests_seam::documents(), missing },
        #[cfg(not(test))]
        missing => SaveFolder { dir: save_folder::documents(), missing },
    }
}

/// A row to settle.
struct RowIn {
    id: u64,
    count: Count,
}

/// The names of a question, settled on a worker before it opens.
struct Settle {
    act: u64,
    round: u64,
    leaving: Leaving,
    /// In the hub's order.
    rows: Vec<RowIn>,
    /// Each open untitled window's number.
    open: BTreeMap<u64, usize>,
    chosen: Option<Option<PathBuf>>,
    looper: Option<LooperHandle>,
}

/// A name by its real folder and its name in lower case: two names for
/// one file through a folder's link, or in another case, count as one.
fn real(path: &Path) -> (PathBuf, String) {
    let folder = path.parent().unwrap_or(path);
    let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    (folder, name)
}

impl Settle {
    fn run(self) {
        let Settle { act, round, leaving, rows, open, chosen, looper } = self;
        // The folder for new documents is looked at only for a new
        // document's row: a share that stopped answering keeps no question
        // about named files from opening.
        let folder = rows.iter().any(|r| matches!(r.count.dest, Dest::NewFile { .. })).then(|| {
            let folder = resolve(chosen.unwrap_or_else(chosen_now));
            #[cfg(test)]
            tests_seam::send(&tests_seam::SETTLED_IN, folder.dir.clone());
            folder
        });
        // The numbers taken there, read once for each language a row's
        // name is in.
        let mut taken: std::collections::HashMap<UntitledWords, BTreeSet<usize>> = std::collections::HashMap::new();
        // Fixed names first: an in-place row's file, gone or not, and each
        // original kept beside a new file, by the name shown and its entry.
        let mut promised: Vec<(Promised, Option<u64>)> = Vec::new();
        for r in &rows {
            match &r.count.dest {
                Dest::InPlace { path, .. } => promised.push((real(path), Some(r.id))),
                Dest::Beside { original, .. } => promised.push((real(original), None)),
                Dest::NewFile { .. } => {}
            }
            if let Some(entry) = &r.count.entry {
                let owner = matches!(r.count.dest, Dest::InPlace { .. }).then_some(r.id);
                promised.push((real(entry), owner));
            }
        }
        let given = |promised: &[(Promised, Option<u64>)], path: &Path, me: u64| {
            let name = real(path);
            promised.iter().any(|(p, owner)| *p == name && *owner != Some(me))
        };
        let mut plans = BTreeMap::new();
        let mut docs = Vec::new();
        for r in &rows {
            let others: BTreeSet<usize> = open.iter().filter(|(id, _)| **id != r.id).map(|(_, n)| *n).collect();
            let (to, number) = match &r.count.dest {
                Dest::InPlace { path, .. } => (path.clone(), None),
                Dest::Beside { base, .. } => {
                    let name = base.file_name().unwrap_or_default();
                    let to = std::iter::once(name.to_os_string())
                        .chain(saving::numbered(name))
                        .take(entry::NAMES_TRIED)
                        .map(|n| base.with_file_name(n))
                        .find(|p| !given(&promised, p, r.id) && std::fs::symlink_metadata(p).is_err())
                        .unwrap_or_else(|| base.clone());
                    (to, None)
                }
                Dest::NewFile { number, ending, words, .. } => {
                    let dir = folder.as_ref().map_or_else(PathBuf::new, |f| f.dir.clone());
                    let folder_real = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                    let taken = taken.entry(words.clone()).or_insert_with(|| words.taken(&dir));
                    let free = |n: usize| {
                        let stem = words.name(n).to_lowercase();
                        !taken.contains(&n) && !others.contains(&n) && !promised.iter().any(|((f, p), _)| *f == folder_real && Path::new(p).file_stem().is_some_and(|s| s.to_string_lossy() == stem))
                    };
                    let n = if free(*number) { *number } else { (1..).find(|n| free(*n)).unwrap_or(*number) };
                    (dir.join(format!("{}.{ending}", words.name(n))), Some(n))
                }
            };
            promised.push((real(&to), Some(r.id)));
            let goes = match &r.count.dest {
                Dest::InPlace { .. } => Goes::InPlace(to.clone()),
                Dest::Beside { .. } => Goes::Beside(to.clone()),
                Dest::NewFile { .. } => Goes::NewFile(to.clone()),
            };
            docs.push(UnsavedDoc { id: r.id, name: r.count.name.clone().into(), goes, bytes: None });
            plans.insert(r.id, (r.count.dest.clone(), to, number, others));
        }
        let promised = Arc::new(promised);
        let plans = plans.into_iter().map(|(id, (dest, to, number, open))| (id, RowPlan { dest, to, number, open, promised: promised.clone() })).collect();
        // Why some go beside their originals (their own files, or the
        // files copies were read from), said once for all of them.
        let beside = rows.iter().filter(|r| matches!(r.count.dest, Dest::Beside { .. })).count();
        let note = (beside > 0).then(|| {
            olo_kit::words::count(
                beside as u64,
                "StyledEdit can’t save 1 document in its own file, so it is saved beside the original under the name shown.",
                "StyledEdit can’t save {n} documents in their own files, so they are saved beside the originals under the names shown.",
            )
            .into()
        });
        // (The plans reach the hub before the question can ask for a row.)
        to_hub(ToHub::Plans(act, round, plans));
        let Some(looper) = looper else { return to_hub(ToHub::SaveAll(act, round, SaveAllEvent::Done(SaveAllAnswer::Cancelled))) };
        let app = Messenger::new(looper, move |_, event| to_hub(ToHub::SaveAll(act, round, event)));
        let question = ask_to_save_all(SaveAll { app: "StyledEdit", leaving, kind: Kind::Documents, docs, folder, note }, app);
        #[cfg(test)]
        {
            tests_seam::send(&tests_seam::ASKED, question.clone());
            tests_seam::wait(&tests_seam::ASK_HELD);
        }
        to_hub(ToHub::Asked(act, round, question));
        #[cfg(test)]
        tests_seam::send(&tests_seam::ASK_TOLD, ());
    }
}

// The window's part.

impl DocView {
    /// What the window is at now.
    pub(crate) fn token(&self) -> Token {
        Token { documents: self.documents, generation: self.doc.generation, saves: self.saves, path: self.path.clone(), unsaved: self.doc.edited() }
    }

    /// StyledEdit is about to agree to end the session with the window at
    /// `at`, for act `.0`'s round `.1` (None: no longer): it says whether
    /// it is still there, idle, and watches from there if so.
    pub(crate) fn watch(&mut self, at: Option<(u64, u64, Token)>) {
        let Some((act, round, at)) = at else {
            self.session_watch = None;
            return;
        };
        let still = self.work == Work::Idle && self.token() == at;
        self.session_watch = still.then_some(at);
        to_hub(ToHub::Watching(act, round, self.id, still));
    }

    /// Changed with unsaved changes since StyledEdit agreed to end the
    /// session, or work started (a read, a save, an export), as `watch`
    /// would not have agreed with it under way: the hub withdraws the
    /// agreement. (Looked at as the window is drawn, which a change makes
    /// it be, and as the work starts, drawn or not.)
    pub(crate) fn check_watch(&mut self) {
        let Some(at) = &self.session_watch else { return };
        let changed = self.documents != at.documents || self.doc.generation != at.generation || self.saves != at.saves || self.path != at.path;
        if self.work != Work::Idle || (changed && self.doc.edited()) {
            self.session_watch = None;
            to_hub(ToHub::Withdrew(self.id));
        }
    }

    /// Where Save All writes this document, from its fields alone. The
    /// protections come first: an original Save All won't write over
    /// goes beside; the rest in place by the in-place rule.
    pub(crate) fn dest(&self) -> Dest {
        let styled = self.mode.is_styled();
        let Some(path) = self.path.clone() else {
            let ending = self.text_extension();
            return match &self.copied_from {
                // A copy goes beside the file it came from: Rich Text, or
                // the text of a Markdown or code window.
                Some(source) => {
                    let ending = if styled { "rtf" } else { ending };
                    Dest::Beside { base: save_folder::beside(source, ending), original: source.clone(), rich: styled }
                }
                None => Dest::NewFile { number: self.untitled, ending, rich: styled && ending == "rtf", words: self.untitled_words.clone() },
            };
        };
        // 1. An old document, styles that can't be read, a look that
        // failed, or a plain file given styles: beside, as Rich Text, or
        // under its own name and type in Markdown or code (E1, E2, E15).
        if self.look_failed || self.styles_unreadable || self.own_unheld().is_some() {
            let base = match styled {
                true => save_folder::beside(&path, "rtf"),
                // (An ending text is never written under gives way to the
                // window's own: "Notes.rtf" in Markdown goes to "Notes.md".)
                false if olo_richtext::format_of(&path).is_some() => save_folder::beside(&path, self.text_extension()),
                false => path.clone(),
            };
            return Dest::Beside { base, original: path, rich: styled };
        }
        // 2. Text at a name read as another kind of document: beside,
        // under the document's own ending.
        if !(styled && doc::is_rich_text(&path)) && olo_richtext::format_of(&path).is_some() {
            let ending = if styled { "txt" } else { self.text_extension() };
            return Dest::Beside { base: save_folder::beside(&path, ending), original: path, rich: false };
        }
        // 3. Its Rich Text file as another program left it when this
        // window read it (no StyledEdit mark), the entry it read known:
        // beside, numbered. (A rewrite after that read fails as changed
        // outside, in place.)
        if styled && doc::is_rich_text(&path) && self.unmarked && self.known.is_some() {
            return Dest::Beside { base: save_folder::beside(&path, "rtf"), original: path, rich: true };
        }
        Dest::InPlace { rich: styled && doc::is_rich_text(&path), path }
    }

    fn count_now(&self) -> Count {
        Count {
            token: self.token(),
            name: self.title(),
            dest: self.dest(),
            entry: self.own_entry.clone().or_else(|| self.copied_entry.clone()),
            busy: self.asking || self.saving.is_some(),
            page_alert: self.page_alert.is_some(),
        }
    }

    /// Counted for an act: answered now, or when its reader or writer
    /// ends.
    pub(crate) fn count(&mut self, act: u64, round: u64) {
        self.pending_count = Some((act, round));
        self.answer_count();
    }

    /// The count waiting for the window to be idle, answered if it is.
    pub(crate) fn answer_count(&mut self) {
        if self.work != Work::Idle {
            return;
        }
        if let Some((act, round)) = self.pending_count.take() {
            to_hub(ToHub::Counted(act, round, self.id, Box::new(self.count_now())));
        }
    }

    /// Its own question and its Save panel put away, as cancelled: the
    /// answer either may still send changes nothing.
    pub(crate) fn put_away(&mut self, cx: &mut Cx<Self>) {
        if let Some(question) = self.question.take() {
            question.close(cx);
        }
        self.asked += 1;
        self.asking = false;
        self.act_turn = None;
        if let Some(s) = self.saving.take() {
            if let Some(window) = &s.window
                && let Some(at) = self.panels.iter().position(|p| matches!(&p.window, crate::PanelWindow::File(w) if w.id() == window.id()))
            {
                let panel = self.panels.remove(at);
                panel.answer.put_away();
                panel.window.close();
            }
            self.stamp_if_waiting(cx);
        }
    }

    /// The window's own question about its changes: for `after` (the
    /// close box, Close, Revert), or for an act (`turn`), whose answer
    /// goes to the hub.
    pub(crate) fn ask(&mut self, after: crate::After, leaving: Leaving, turn: Option<(u64, u64)>, cx: &mut Cx<Self>) {
        self.asking = true;
        self.asked += 1;
        let (asked, token) = (self.asked, self.token());
        let title = self.title();
        let doc = cx.view_ref();
        #[cfg(test)]
        tests_seam::asked_one(title.clone());
        self.question = ask_to_save(cx, "StyledEdit", &title, leaving, move |choice, cx| {
            let (choice, token) = (*choice, token.clone());
            doc.update(cx, move |d, cx| d.unsaved_answered(asked, token, after, leaving, turn, choice, cx));
        });
        // (No window could be opened for it: as cancelled, so a later
        // close or Quit asks again.)
        if self.question.is_none() {
            self.asking = false;
            if let Some((act, round)) = turn {
                to_hub(ToHub::One(act, round, self.id, OneWord::Ended));
            }
        }
    }

    /// Its question or its Save panel comes forward: the act it is up
    /// for was asked for again (E9).
    pub(crate) fn forward(&mut self, cx: &mut Cx<Self>) {
        if let Some(panel) = self.saving.as_ref().and_then(|s| s.window.as_ref()) {
            olo_kit::raise(Some(panel));
        } else if let Some(question) = &self.question {
            question.with(cx, |w| w.activate_window());
        } else if self.asking {
            cx.activate_window();
        }
    }

    /// The window's question answered: dropped when it was put away or
    /// asked again since. Don't Save given at another revision than it
    /// was asked at discards nothing (E14): the window asks again, or for
    /// an act the act counts again.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unsaved_answered(&mut self, asked: u64, token: Token, after: crate::After, leaving: Leaving, turn: Option<(u64, u64)>, choice: Option<Unsaved>, cx: &mut Cx<Self>) {
        if asked != self.asked {
            return;
        }
        self.asking = false;
        self.question = None;
        let word = |word| {
            if let Some((act, round)) = turn {
                to_hub(ToHub::One(act, round, self.id, word));
            }
        };
        match choice {
            None => word(OneWord::Ended),
            Some(Unsaved::DontSave) if token != self.token() => match turn {
                Some(_) => word(OneWord::Changed),
                None => self.ask(after, leaving, turn, cx),
            },
            Some(Unsaved::DontSave) if turn.is_some() => word(OneWord::DontSave),
            Some(Unsaved::DontSave) => self.finish(after, cx),
            Some(Unsaved::Save) => match turn {
                Some(turn) => self.act_save(turn, cx),
                None => self.save(None, after, cx),
            },
        }
    }

    /// The window's question answered with `choice` now, as asked at
    /// the revision it is at: what a test does in place of a click.
    #[cfg(test)]
    pub(crate) fn answer_question(&mut self, after: crate::After, choice: Unsaved, cx: &mut Cx<Self>) {
        let (asked, token) = (self.asked, self.token());
        self.unsaved_answered(asked, token, after, Leaving::Closing, None, Some(choice), cx);
    }

    /// The act's one document asked about, with the act's words: its own
    /// question or panel put away first.
    pub(crate) fn ask_one(&mut self, act: u64, round: u64, leaving: Leaving, cx: &mut Cx<Self>) {
        self.put_away(cx);
        // (Saved or busy since the count: counted again.)
        if !self.doc.edited() || self.work != Work::Idle {
            return to_hub(ToHub::One(act, round, self.id, OneWord::Saved));
        }
        cx.activate_window();
        self.ask(crate::After::Nothing, leaving, Some((act, round)), cx);
    }

    /// Save, for the act's one document: its end tells the hub once.
    fn act_save(&mut self, turn: (u64, u64), cx: &mut Cx<Self>) {
        self.act_turn = Some(turn);
        self.save(None, crate::After::Nothing, cx);
        self.act_if_ended();
    }

    /// The act's word, once.
    pub(crate) fn act_word(&mut self, word: OneWord) {
        if let Some((act, round)) = self.act_turn.take() {
            to_hub(ToHub::One(act, round, self.id, word));
        }
    }

    /// The act's save ended with nothing written and nothing in hand.
    pub(crate) fn act_if_ended(&mut self) {
        if self.work == Work::Idle && self.saving.is_none() {
            self.act_word(OneWord::Ended);
        }
    }

    /// A row's turn: saved where its plan says, unless the window goes
    /// elsewhere now, has nothing unsaved or is busy (then left for the
    /// next question).
    pub(crate) fn save_row(&mut self, act: u64, round: u64, report: Report, plan: RowPlan, cx: &mut Cx<Self>) {
        if !self.doc.edited() || self.work != Work::Idle || self.saving.is_some() || self.asking || self.dest() != plan.dest {
            return report.left();
        }
        let promised = Arc::new(plan.promised.iter().filter(|(_, owner)| *owner != Some(self.id)).map(|(p, _)| p.clone()).collect());
        let to = match &plan.dest {
            Dest::InPlace { path, .. } => saving::RowTo::InPlace { path: path.clone(), known: self.known.clone() },
            Dest::Beside { base, .. } => saving::RowTo::New { to: plan.to.clone(), next: saving::NextName::Numbered { base: base.file_name().unwrap_or_default().to_os_string() } },
            Dest::NewFile { ending, words, .. } => saving::RowTo::New {
                to: plan.to.clone(),
                next: saving::NextName::Untitled { number: plan.number.unwrap_or(self.untitled), ending: (*ending).to_owned(), open: plan.open.clone(), words: words.clone() },
            },
        };
        let job = saving::RowJob { to, rich: plan.dest.rich(), promised };
        let new = !matches!(plan.dest, Dest::InPlace { .. });
        let document = self.document();
        let generation = document.generation;
        let own = self.own_file();
        self.start_writing(plan.to.clone(), generation, crate::After::Row(act, round), cx);
        let to = cx.messenger();
        let path = plan.to;
        #[cfg(test)]
        let held = self.held.take();
        #[cfg(test)]
        let calls = self.calls.take();
        std::thread::spawn(move || {
            #[cfg(test)]
            crate::wait_for_test(held);
            let stopped = || report.stopped();
            #[cfg(test)]
            let outcome = match &calls {
                Some(calls) => saving::row(&document, &job, &**calls, &stopped),
                None => saving::row(&document, &job, &entry::System, &stopped),
            };
            #[cfg(not(test))]
            let outcome = saving::row(&document, &job, &entry::System, &stopped);
            let end = match outcome {
                saving::RowOutcome::Saved { at, written, stamp } => RowEnd::Saved { at, written, stamp },
                saving::RowOutcome::Stopped => RowEnd::Left,
                saving::RowOutcome::Failed { why, put } => {
                    let reason = match why {
                        saving::RowWhy::Io(at, error) => report.reason(&at, &error),
                        saving::RowWhy::Reason(reason) => report.reason_because(reason),
                        saving::RowWhy::Said(said) => said,
                    };
                    // (Only a file under the window's own entry is the
                    // window's to take.)
                    let put = put.filter(|(written, ..)| own.as_ref().and_then(saving::Own::entry).is_some_and(|own| own == *written));
                    RowEnd::Failed { reason, put }
                }
            };
            to.send(DocMsg::RowDone { act, round, generation, path, new, end, report: Box::new(report) });
        });
    }

    /// A row's write ended: the window takes the outcome, then its report
    /// is ended, so the count after the question finds the window as the
    /// report said.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn row_done(&mut self, act: u64, round: u64, generation: u64, path: PathBuf, new: bool, end: RowEnd, report: Report, cx: &mut Cx<Self>) {
        match &self.work {
            Work::Writing { to, generation: written, after: crate::After::Row(..) } if *to == path && *written == generation => {}
            _ => return report.left(),
        }
        self.work = Work::Idle;
        self.saving_said.store(false, std::sync::atomic::Ordering::Relaxed);
        cx.invalidate();
        match end {
            RowEnd::Saved { at, written, stamp } => {
                let identity = written.identity;
                self.adopt(&at, written, stamp, generation, cx);
                if new {
                    to_hub(ToHub::RowFile(act, round, at.clone(), identity));
                }
                report.saved(at);
            }
            RowEnd::Failed { reason, put } => {
                // The new file is under the window's own name, its folder
                // not synced: the window takes it and stays unsaved.
                if let Some((written, identity, now)) = put {
                    self.identity = Some(identity);
                    self.known = Some((identity, written.clone()));
                    self.own_entry = Some(written);
                    self.legacy = Some(false);
                    self.wrote_own_file();
                    self.on_disk = now;
                    self.doc.saved_generation = 0;
                }
                report.failed_as(reason);
            }
            RowEnd::Left => report.left(),
        }
        self.stamp_if_waiting(cx);
        #[cfg(test)]
        if let Some(tell) = self.saved_tell.take() {
            let _ = tell.send(());
        }
    }

    /// The file a row wrote is the window's now: its name, what it is,
    /// and the revision written. Its text, mode, selection and Undo stay
    /// as they are.
    fn adopt(&mut self, at: &Path, written: doc::Written, stamp: Stamp, generation: u64, cx: &mut Cx<Self>) {
        self.change_waits = false;
        self.stamps += 1;
        self.on_disk = stamp;
        self.identity = Some(written.identity);
        self.known = Some((written.identity, written.entry.clone()));
        self.own_entry = Some(written.entry.clone());
        self.legacy = Some(false);
        self.wrote_own_file();
        self.checking_styles = false;
        if self.path.as_deref() != Some(at) {
            self.path = Some(at.to_path_buf());
            self.read_only = false;
            self.copied_from = None;
            self.copied_entry = None;
            self.set_title(cx);
        }
        self.real_folder = doc::real_folder(&written.entry).filter(|real| Some(*real) != at.parent()).map(Path::to_path_buf);
        self.latin1 = false;
        self.doc.saved_generation = generation;
        if self.mode.is_styled() {
            self.rich = doc::is_rich_text(at);
        }
        to_hub(ToHub::Showing(self.id, self.path.clone()));
        self.page_only_here = written.page != doc::PageKept::Yes;
        // The header and footer couldn't be kept beside the file: said
        // once the Save All window has gone (E5), and counted as said
        // only then.
        if written.page != doc::PageKept::Yes && !self.page_not_kept_said && self.page_alert.is_none() {
            let part_too_long = self.doc.page.as_ref().is_some_and(|p| p.header.iter().chain(&p.footer).any(|part| part.chars().count() > doc::PAGE_PART));
            self.page_alert = Some(PageAlert { name: file_name(at), too_long: written.page == doc::PageKept::TooLong && part_too_long });
        }
    }

    /// Closes the window for the act if its revision still matches.
    /// An export that began after the count gets to finish first.
    pub(super) fn close_if(&mut self, close: CloseIf, cx: &mut Cx<Self>) {
        if self.token() == close.token && (close.discard || !self.doc.edited()) {
            match &mut self.work {
                Work::Idle => {
                    self.put_away(cx);
                    return cx.close_window();
                }
                Work::Exporting { follow, .. } => {
                    follow.close = Some(close);
                    return;
                }
                _ => {}
            }
        }
        to_hub(ToHub::Kept(close.act, close.round, self.id));
    }

    /// The act is over: the alert about a header and footer a row
    /// couldn't keep, if one waits. The window comes forward first, so
    /// the alert, which comes forward as it opens, ends in front of it
    /// with the keyboard. (Brought forward after, the window took the
    /// keyboard from its alert, and Return typed into the document.) With
    /// an alert of its own already up (a read's error, which this alert
    /// waits for), the window stays where it is, and that alert keeps the
    /// keyboard.
    pub(crate) fn act_over(&mut self, front: bool, cx: &mut Cx<Self>) {
        if front && !self.read_error_up && !self.page_alert_up {
            cx.activate_window();
        }
        self.say_page_alert(cx);
    }

    /// Whether the window may close now. With the alert about a header
    /// and footer a row couldn't keep still to say, they are only here:
    /// it is said first and the window stays, for the person to read it
    /// (E5), whatever the act is at. The next Close closes.
    pub(crate) fn closes_now(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.page_alert.is_none() {
            return true;
        }
        self.say_page_alert(cx);
        false
    }

    /// Says the alert about a header and footer a save couldn't keep, if
    /// one waits: counted as said only once it is up. (One that couldn't
    /// be opened waits on, for the next Close. One alert at a time: due
    /// while another is up or waits, or while a read is under way, it
    /// comes after them, `next_alert`.)
    pub(crate) fn say_page_alert(&mut self, cx: &mut Cx<Self>) {
        if self.page_alert.is_none() {
            return;
        }
        if self.read_error_up || self.page_alert_up || self.read_error_waits.is_some() || matches!(self.work, crate::Work::Reading(_)) {
            self.page_alert_waits = true;
            return;
        }
        let Some(alert) = self.page_alert.take() else { return };
        let said = crate::page_not_kept_said(&alert.name, alert.too_long);
        let doc = cx.view_ref();
        if olo_kit::widgets::open_alert(cx, "StyledEdit", "warning", &said, &["OK"], move |_, cx| doc.update(cx, |d, cx| d.alert_put_away(cx))).is_some() {
            self.page_not_kept_said = true;
            self.page_alert_up = true;
        } else {
            self.page_alert = Some(alert);
        }
    }
}

// The receipt of what a run saved, and what it shows.

/// A run's receipt: each folder it saved into, with the files it wrote
/// there as it wrote them.
#[derive(Serialize, Deserialize, Default)]
struct Receipt {
    folders: Vec<Saved>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    #[serde(with = "crate::snapshot_path")]
    folder: Option<PathBuf>,
    files: Vec<SavedFile>,
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    #[serde(with = "crate::snapshot_path")]
    path: Option<PathBuf>,
    identity: Identity,
}

/// Where receipts are kept.
fn receipts() -> PathBuf {
    olo_xdg::state_dir().join("styled-edit/saved")
}

/// Writes a receipt for `new_files`, with what each is (`written`):
/// its name, 64 hex digits, or None when it couldn't be kept. Whole and
/// renamed into place; the oldest go past `RECEIPTS_KEPT`.
fn record(new_files: &[PathBuf], written: &[(PathBuf, Identity)]) -> Option<String> {
    let mut receipt = Receipt::default();
    for path in new_files {
        let Some((_, identity)) = written.iter().find(|(p, _)| p == path) else { continue };
        let folder = path.parent().map(Path::to_path_buf);
        let file = SavedFile { path: Some(path.clone()), identity: *identity };
        match receipt.folders.iter_mut().find(|s| s.folder == folder) {
            Some(saved) => saved.files.push(file),
            None => receipt.folders.push(Saved { folder, files: vec![file] }),
        }
    }
    if receipt.folders.is_empty() {
        return None;
    }
    // (One too long to be read back is not kept: the notice has no Show
    // in Tracker then.)
    let json = serde_json::to_vec(&receipt).ok().filter(|json| json.len() as u64 <= RECEIPT_BYTES)?;
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let dir = receipts();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    // (Made new and the account's alone, then renamed whole into place;
    // removed again if it couldn't be.)
    let part = dir.join(format!(".{name}.part"));
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part).ok()?;
    if (&file).write_all(&json).is_err() || std::fs::rename(&part, dir.join(&name)).is_err() {
        let _ = std::fs::remove_file(&part);
        return None;
    }
    prune(&dir);
    Some(name)
}

/// Whether `name` is a receipt's: 64 hex digits.
fn is_receipt(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The oldest receipts removed, past `RECEIPTS_KEPT`.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut kept: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_receipt) && e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if kept.len() <= RECEIPTS_KEPT {
        return;
    }
    kept.sort();
    for (_, path) in &kept[..kept.len() - RECEIPTS_KEPT] {
        let _ = std::fs::remove_file(path);
    }
}

impl Receipt {
    /// As StyledEdit writes one: each folder named whole, with a file or
    /// more, each named whole in that folder by a name of its own (not
    /// `.` or `..`). No name has a NUL in it.
    fn as_written(&self) -> bool {
        use std::os::unix::ffi::OsStrExt as _;
        let whole = |p: &Path| p.is_absolute() && !p.as_os_str().as_bytes().contains(&0);
        // (The last part as written: `Path` reads “Plan.md/.” as “Plan.md”.)
        let named = |p: &Path| p.file_name().is_some_and(|name| p.as_os_str().as_bytes().rsplit(|&b| b == b'/').next() == Some(name.as_bytes()));
        !self.folders.is_empty()
            && self.folders.iter().all(|saved| {
                let folder = saved.folder.as_deref().filter(|f| whole(f));
                folder.is_some() && !saved.files.is_empty() && saved.files.iter().all(|f| f.path.as_deref().is_some_and(|p| whole(p) && named(p) && p.parent() == folder))
            })
    }
}

/// The receipt named `receipt` (64 hex digits, checked), if it is a plain
/// file of a receipt's size, as StyledEdit writes one. Never read through
/// a link, nor waited on: a pipe at its name is no receipt.
fn read_receipt(receipt: &str) -> Option<Receipt> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(receipts().join(receipt)).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > RECEIPT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    (&file).take(RECEIPT_BYTES).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice::<Receipt>(&bytes).ok().filter(Receipt::as_written)
}

/// What `receipt` (64 hex digits, checked) still shows, as Tracker can be
/// sent it (`tracker::to_show`): each file it names that is still a plain
/// file (no link) and still the one written, and a folder still there
/// with none of those to show. Folders that have gone are left out.
/// Looks at the disk.
fn still_there(receipt: &str) -> Vec<PathBuf> {
    let Some(receipt) = read_receipt(receipt) else { return Vec::new() };
    let mut shown = Vec::new();
    for saved in receipt.folders {
        let files: Vec<PathBuf> = saved
            .files
            .into_iter()
            .filter_map(|f| {
                let path = f.path?;
                let meta = std::fs::symlink_metadata(&path).ok()?;
                (meta.file_type().is_file() && Identity::of(&meta) == f.identity).then_some(path)
            })
            .collect();
        shown.extend(olo_kit::tracker::to_show(saved.folder.as_deref(), files));
    }
    shown
}

/// Reveals what `receipt` still shows in Tracker, with one request, or
/// asks nothing when nothing is left.
fn show_saved(receipt: &str) {
    let shown = still_there(receipt);
    // (A test hears every request, an empty one too.)
    #[cfg(test)]
    return tests_seam::revealed(shown);
    #[cfg(not(test))]
    if !shown.is_empty()
        && let Err(error) = olo_kit::tracker::reveal(&shown)
    {
        tracing::warn!(%error, "StyledEdit couldn't show its saved files in Tracker");
    }
}

/// What tests see of the notice and the reveal, in place of the
/// notifications centre and Tracker, which a test never reaches.
#[cfg(test)]
pub(crate) mod tests_seam {
    use super::*;
    use olo_kit::notify::Note;

    /// A notice as shown, with its receipt.
    pub type Shown = (Note, Option<String>);

    /// The notices made, with their receipts.
    pub static NOTES: Mutex<Option<mpsc::Sender<Shown>>> = Mutex::new(None);
    /// What Tracker was asked to reveal.
    pub static REVEALS: Mutex<Option<mpsc::Sender<Vec<PathBuf>>>> = Mutex::new(None);
    /// A hold on the notice's worker, before it writes its receipt.
    pub static NOTICE_HELD: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

    /// Each question as it opens.
    pub static ASKED: Mutex<Option<mpsc::Sender<WindowHandle<SaveAllQuestion>>>> = Mutex::new(None);
    /// Each document's own question as it opens: its name.
    pub static ASKED_ONE: Mutex<Option<mpsc::Sender<String>>> = Mutex::new(None);
    /// A hold on the worker that opened the question, before it tells the
    /// app: an answer can come first.
    pub static ASK_HELD: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);
    /// Told once that worker has told the app: what a test sends the app
    /// after this comes after the question.
    pub static ASK_TOLD: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);
    /// How each act ended, sent once its windows are told: "closed"
    /// (every document), "ended" (with documents open), "alerts" (saved,
    /// with alerts to read); and
    /// "reported" when its failure report is up, the act waiting for it.
    pub static ENDED: Mutex<Option<mpsc::Sender<&'static str>>> = Mutex::new(None);
    /// Each read of the folder for new documents the app took, and the
    /// language its numbers were read in.
    pub static FOLDERS: Mutex<Option<mpsc::Sender<(PathBuf, &'static str)>>> = Mutex::new(None);
    /// Each look at the folder for new documents a question's names were
    /// settled with.
    pub static SETTLED_IN: Mutex<Option<mpsc::Sender<PathBuf>>> = Mutex::new(None);

    /// Each act's end and each document's own question, in the order
    /// they came: "ended HOW" and "asked NAME". A test that listens just
    /// before a step hears which of them came first.
    pub static HEARD: Mutex<Option<mpsc::Sender<String>>> = Mutex::new(None);

    /// An act ended `how`: told to `ENDED` and `HEARD`.
    pub fn ended(how: &'static str) {
        send(&HEARD, format!("ended {how}"));
        send(&ENDED, how);
    }

    /// A document's own question about `name` opening: told to
    /// `ASKED_ONE` and `HEARD`.
    pub fn asked_one(name: String) {
        send(&HEARD, format!("asked {name}"));
        send(&ASKED_ONE, name);
    }

    pub fn send<T>(seam: &Mutex<Option<mpsc::Sender<T>>>, value: T) {
        if let Some(tx) = lock(seam).as_ref() {
            let _ = tx.send(value);
        }
    }

    /// A seam's receiving end, put in place.
    pub fn listen<T>(seam: &Mutex<Option<mpsc::Sender<T>>>) -> mpsc::Receiver<T> {
        let (tx, rx) = mpsc::channel();
        *lock(seam) = Some(tx);
        rx
    }

    pub fn noted(note: &Note, receipt: Option<&str>) {
        send(&NOTES, (note.clone(), receipt.map(str::to_owned)));
    }

    pub fn revealed(paths: Vec<PathBuf>) {
        send(&REVEALS, paths);
    }

    pub fn wait(held: &Mutex<Option<mpsc::Receiver<()>>>) {
        let held = lock(held).take();
        if let Some(rx) = held {
            let _ = rx.recv_timeout(std::time::Duration::from_secs(75));
        }
    }

    /// The folder for new documents when none is chosen: an empty one
    /// made for the test process alone, removed as the process ends.
    pub fn documents() -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        extern "C" fn remove() {
            if let Some(dir) = DIR.get() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        DIR.get_or_init(|| {
            let dir = tempfile::Builder::new().prefix("styled-edit-documents-").tempdir().unwrap().keep();
            // SAFETY: `remove` touches nothing but `DIR`, set by now.
            unsafe { libc::atexit(remove) };
            dir
        })
        .clone()
    }

    /// Where the receipt `name` is kept.
    pub fn receipt_at(name: &str) -> PathBuf {
        receipts().join(name)
    }

    /// The receipt `name` as kept.
    pub fn receipt(name: &str) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let bytes = std::fs::read(receipts().join(name)).unwrap();
        let receipt: Receipt = serde_json::from_slice(&bytes).unwrap();
        receipt.folders.into_iter().map(|s| (s.folder.unwrap(), s.files.into_iter().filter_map(|f| f.path).collect())).collect()
    }
}
