//! Save All in Viewer: Quit, and Deskbar's Close All, over the windows
//! with unsaved edits, asked once ([`olo_kit::save_all`]).
//!
//! A picture or a PDF Viewer can write is saved in place, and only over
//! the file its window read or last wrote: one another program wrote
//! meanwhile fails its row. A picture in a format Viewer can't write
//! (HEIC, AVIF) is saved as the PNG Save As would propose, “NAME
//! copy.png” beside it, and the window shows that file from then on. A
//! video's edits are exported beside it as “NAME (edited).mp4”, as
//! Export… would with its usual choices. A window whose export is under
//! way is never listed: the act waits for it.
//!
//! A run that made new files says where in one notification, whose Show
//! in Tracker starts Viewer again with `--show-saved=RECEIPT`: Viewer
//! reveals only files it wrote that are still as it wrote them
//! ([`olo_kit::save_all::receipt`]).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::Duration,
};

use olo_kit::{
    Cx, WindowHandle, WindowId,
    files::Identity,
    notify::{NoteEvent, NoteId, Notifier},
    save_all::{Count, Do, OneWord, ToWindow, Turn, receipt},
    save_folder,
    widgets::{Goes, Kind, Leaving, Reason, Report, SaveAll, SaveAllEvent, SaveAllQuestion, Unsaved, UnsavedDoc, WordedSaveAll, ask_to_save},
};
use olo_preview::edit::{self, Op, Put, SaveWhy};

use crate::{After, Content, Doc, DocMsg, Hub, PendingSave, SaveTarget, ToHub, file_name, is_pdf, pdfview, to_hub, video_edit};

/// Viewer's desktop entry: its notifications come from it.
#[cfg_attr(test, allow(dead_code))]
const ENTRY: &str = "olo-viewer";

/// Its folder in the state folder, where its receipts are kept.
const STATE: &str = "viewer";

/// How long Viewer runs on for a notification on its way, and for a
/// Show in Tracker that Tracker hasn't answered, at most: a receipt
/// folder or Tracker that stopped answering never holds it open for
/// longer.
#[cfg(not(test))]
const NOTICE_WITHIN: Duration = Duration::from_secs(5);
/// (A test holds the notice for as long as it needs, up to its hang
/// guard.)
#[cfg(test)]
const NOTICE_WITHIN: Duration = Duration::from_secs(75);

/// What a window is at, as the act compares it: the file it shows, the
/// saves made of it, and its edits.
#[derive(Clone, PartialEq)]
pub(crate) struct At {
    load: u64,
    path: PathBuf,
    saved: u64,
    edits: AtEdits,
}

#[derive(Clone, PartialEq)]
enum AtEdits {
    None,
    Picture(Vec<Op>),
    Pdf(pdfview::QuestionEdits),
    Video { now: video_edit::Edits, exported: bool, exporting: bool },
}

/// What a window's row needs.
#[derive(Clone)]
pub(crate) struct Row {
    name: String,
    path: PathBuf,
    kind: RowKind,
}

/// How a window's edits are saved.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RowKind {
    /// In its own file.
    InPlace,
    /// As a PNG beside it (a picture in a format Viewer can't write).
    Copy,
    /// A video's edits, exported beside it.
    Video,
}

/// How a row is saved, as the question showed it.
#[derive(Clone)]
pub(crate) struct Plan {
    pub kind: RowKind,
    /// The file the window showed.
    pub path: PathBuf,
    /// Where it goes, or why the question couldn't offer a name.
    pub to: Result<PathBuf, String>,
    /// Every name the question gave its rows, their own files' among
    /// them, one list for all: a new file whose name is taken late goes on
    /// to the next free after its own, past these.
    pub promised: Arc<[PathBuf]>,
}

/// What a row's save made, worded on the worker that made it: where it
/// went, as it was written.
#[derive(Clone)]
pub(crate) enum RowEnd {
    Saved(PathBuf, Option<Identity>),
    Failed(String),
    Left,
}

/// What Save All asked of a window, not done yet.
pub(crate) enum ActHere {
    /// The act's question about this one window is up.
    Asking(Turn),
    /// Its row being saved, for the question of `turn`.
    Saving { turn: Turn, report: Report, plan: Plan },
    /// Its row being exported by the video editor it names. The export's
    /// worker has the row's report and ends it, even once that editor or
    /// this window has gone.
    Exporting(u64),
    /// Asked to close once the export of the editor it names ends, if
    /// nothing newer is unsaved.
    CloseAfter(Turn, u64),
}

/// What a window, the question and the notification tell the hub about
/// the act.
pub(crate) enum ActWord {
    CloseAll(Vec<WindowId>),
    Counted(Turn, u64, Count<At, Row>),
    One(Turn, u64, OneWord),
    Kept(Turn, u64, bool),
    Plans(Turn, BTreeMap<u64, Plan>),
    Asked(Turn, WindowHandle<SaveAllQuestion>),
    /// What the question said. Its last word (done, or closed) comes with
    /// the hold that keeps Viewer running while the question is up: the
    /// question can outlive every document window (a video's export goes
    /// on after its window), and its last word comes to the hub by way of
    /// the app's looper, so the question's own window closing would
    /// otherwise end Viewer before the run's new files were noticed.
    Question(Turn, SaveAllEvent, Option<olo_kit::ExpectedWindow>),
    /// The question for `.0` is worded and about to open: the hub sends
    /// back the hold that keeps Viewer running while it is up, if the act
    /// still waits for it, and drops the sender otherwise.
    Opening(Turn, mpsc::Sender<olo_kit::ExpectedWindow>),
    /// A new file a row of the question for `.0` made, as it was
    /// written: what that run's notice may reveal.
    Wrote(Turn, PathBuf, Identity),
    /// The export a window was counted making has ended: whether it went
    /// through (a failed or cancelled one did not).
    Finished(u64, bool),
    Note(NoteEvent),
    Noted(NoteId, String),
    /// Log Out, Restart or Shut Down asks, or its act stopped.
    Session(olo_kit::SessionEndEvent),
    /// Window `.0` changed after Viewer agreed to end the session.
    Withdrew(u64),
    /// Window `.1`'s answer to its watch of turn `.0`: still where its
    /// count found it (`Act::watching`).
    Watching(Turn, u64, bool),
}

/// The hub's part of the act.
#[derive(Default)]
pub(crate) struct HubAct {
    act: olo_kit::save_all::Act<At, Row, Plan>,
    looper: Option<olo_kit::LooperHandle>,
    /// The new files rows made, as they were written, by the turn of the
    /// question each was for: taken with that run's notice
    /// (`Hub::notify`), whatever act is on by then, or dropped as its
    /// question closes without one.
    pub(crate) written: Vec<(Turn, PathBuf, Identity)>,
    notes: Option<Notifier>,
    /// The notices shown while Viewer runs, with their receipts.
    pub(crate) noted: Vec<(NoteId, String)>,
}

impl Hub {
    /// Serves Save All: Deskbar's Quit and Close All come to the hub as
    /// acts, and the question's answers reach it on the app's looper.
    /// ⌘Q in a window with no Quit of its own (the question, a Save
    /// panel, an alert) is Viewer's Quit too, never a quit that leaves
    /// the edits unasked.
    pub(crate) fn serve(&mut self, app: &mut olo_kit::AppCx) {
        self.save_all.looper = Some(app.looper().handle());
        olo_kit::on_quit_requested(app, |_| to_hub(ToHub::Quit));
        olo_kit::menu::on_quit_shortcut(|| to_hub(ToHub::Quit));
        olo_kit::on_close_all_requested(app, |_, ids| to_hub(ToHub::Act(ActWord::CloseAll(ids))));
        olo_kit::on_session_ending(app, |_, event| to_hub(ToHub::Act(ActWord::Session(event))));
    }

    /// Log Out, Restart or Shut Down asks (an act over every window that
    /// closes nothing), or its act stopped.
    fn session_event(&mut self, event: olo_kit::SessionEndEvent) {
        let said = match event {
            olo_kit::SessionEndEvent::Ending { serial, why } => {
                self.docs.retain(|d| d.window.is_open());
                let docs = self.docs.iter().map(|d| d.id).collect();
                self.save_all.act.start_session(docs, olo_kit::SessionEnding::new(serial, why))
            }
            olo_kit::SessionEndEvent::Cancelled { serial } => self.save_all.act.session_cancelled(serial),
        };
        self.carry_out(said);
    }

    /// Quit (`None`) or Close All of `ids`: one act over the windows.
    pub(crate) fn start_act(&mut self, ids: Option<Vec<WindowId>>) {
        self.docs.retain(|d| d.window.is_open());
        let (docs, others) = match ids {
            None => (self.docs.iter().map(|d| d.id).collect(), None),
            Some(ids) => {
                let ours = |w: &WindowId| self.docs.iter().find(|d| d.window.id() == *w).map(|d| d.id);
                let docs = ids.iter().filter_map(ours).collect();
                let others = ids.iter().filter(|w| ours(w).is_none()).copied().collect();
                (docs, Some(others))
            }
        };
        let said = self.save_all.act.start(docs, others);
        self.carry_out(said);
    }

    pub(crate) fn act_word(&mut self, word: ActWord) {
        let act = &mut self.save_all.act;
        let said = match word {
            ActWord::CloseAll(ids) => return self.start_act(Some(ids)),
            ActWord::Session(event) => return self.session_event(event),
            ActWord::Withdrew(id) => act.changed(id),
            ActWord::Watching(turn, id, still) => act.watching(turn, id, still),
            ActWord::Counted(turn, id, count) => act.counted(turn, id, count),
            ActWord::One(turn, id, word) => act.one(turn, id, word),
            ActWord::Kept(turn, id, halt) => act.kept(turn, id, halt),
            // (Gone through, or the editor gone: the act goes on and counts
            // the window again. Failed or cancelled: the act ends, and the
            // window comes forward with its editor's word on why.)
            ActWord::Finished(id, ok) => act.finished(id, ok),
            ActWord::Plans(turn, plans) => return act.planned(turn, plans),
            ActWord::Asked(turn, question) => return act.asked(turn, question),
            ActWord::Opening(turn, hold) => {
                if act.asking(turn) {
                    let _ = hold.send(olo_kit::expect_window());
                }
                return;
            }
            ActWord::Question(turn, event, hold) => {
                // (Its last word: what its run wrote and didn't say goes.)
                if matches!(event, SaveAllEvent::Closed) {
                    self.save_all.written.retain(|(t, ..)| *t != turn);
                }
                // (Ended: Viewer runs on for its notice, if it has one,
                // and for any window still open, once the question's hold
                // goes.)
                let said = act.event(turn, event);
                self.carry_out(said);
                return drop(hold);
            }
            // (A name the same run writes again is the file there now: a
            // row writes only at a name nothing holds, so the one before
            // has gone.)
            ActWord::Wrote(turn, path, identity) => {
                self.save_all.written.retain(|(t, p, _)| *t != turn || *p != path);
                return self.save_all.written.push((turn, path, identity));
            }
            ActWord::Note(event) => return self.note_event(event),
            ActWord::Noted(id, receipt) => return receipt::remember(&mut self.save_all.noted, id, receipt),
        };
        self.carry_out(said);
    }

    /// A window of the act has gone.
    /// Window `id` opened: while Log Out asks, it joins the act, and after
    /// Viewer agreed to it the agreement is withdrawn (`Act::opened`).
    pub(crate) fn act_opened(&mut self, id: u64) {
        let said = self.save_all.act.opened(id);
        self.carry_out(said);
    }

    pub(crate) fn act_closed(&mut self, id: u64) {
        let said = self.save_all.act.closed(id);
        self.carry_out(said);
    }

    /// What the act says to do, done.
    fn carry_out(&mut self, said: Vec<Do<At, Row, Plan>>) {
        let mut todo = std::collections::VecDeque::from(said);
        while let Some(next) = todo.pop_front() {
            match next {
                // (Gone before it heard: out of the act. A report it
                // carried says it was left.)
                Do::Tell(id, word) => {
                    let told = self.docs.iter().find(|d| d.id == id && d.window.is_open()).is_some_and(|d| d.window.messenger().send(DocMsg::Act(word)));
                    if !told {
                        todo.extend(self.save_all.act.closed(id));
                    }
                }
                Do::Ask { turn, leaving, rows } => {
                    let looper = self.save_all.looper.clone();
                    std::thread::spawn(move || settle(turn, leaving, rows, looper));
                }
                Do::Closed(None) => olo_kit::close_all_and_quit(),
                Do::Closed(Some(others)) => olo_kit::request_close_windows(&others),
                Do::Ended => self.tell_all(|| DocMsg::ActOver),
                Do::NewFiles(turn, files) => self.notify(turn, files),
                Do::Answer(ending, answer) => {
                    #[cfg(test)]
                    tests_seam::answered(answer);
                    ending.answer(answer);
                }
            }
        }
    }

    fn notifier(&mut self) -> Notifier {
        self.save_all
            .notes
            .get_or_insert_with(|| {
                #[cfg(test)]
                return Notifier::unconnected();
                #[cfg(not(test))]
                Notifier::with_events("Viewer", ENTRY, |e| to_hub(ToHub::Act(ActWord::Note(e))))
            })
            .clone()
    }

    /// The notice of the new files a run made (a picture's PNG copy, an
    /// exported video), sent on a worker, with the receipt its Show in
    /// Tracker reveals: without one when the receipt couldn't be kept.
    /// Viewer runs on until it is sent, for `NOTICE_WITHIN` at most.
    fn notify(&mut self, turn: Turn, new_files: Vec<PathBuf>) {
        // (What the run of this turn wrote, and nothing of another's.)
        let (written, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.save_all.written).into_iter().partition(|(t, ..)| *t == turn);
        self.save_all.written = kept;
        let written: Vec<(PathBuf, Identity)> = written.into_iter().map(|(_, path, identity)| (path, identity)).collect();
        let hold = olo_kit::expect_window();
        let notes = self.notifier();
        let (done, ended) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _ = ended.recv_timeout(NOTICE_WITHIN);
            drop(hold);
            #[cfg(test)]
            tests_seam::let_go();
        });
        std::thread::spawn(move || {
            // (No Show in Tracker when Tracker can be sent nothing of them.)
            let receipt = olo_kit::tracker::can_show(&new_files).then(|| receipt::record(STATE, &new_files, &written)).flatten();
            let mut note = save_folder::note(&new_files);
            if let Some(receipt) = &receipt {
                let arg = format!("{}{receipt}", olo_protocol::notifications::SHOW_SAVED);
                note = note.action("default", "Show in Tracker").shows([arg.clone()]).action("show", "Show in Tracker").runs("show", [arg]);
            }
            // (The hub has the receipt before the notice goes: a click on
            // the notice, or its close, comes after it.)
            let id = notes.new_id();
            if let Some(receipt) = &receipt {
                to_hub(ToHub::Act(ActWord::Noted(id, receipt.clone())));
            }
            notes.show(Some(id), note.clone());
            #[cfg(test)]
            tests_seam::shown(id);
            #[cfg(test)]
            tests_seam::noted(note, receipt);
            // (A click on the notice as it showed is the hub's before
            // Viewer may end.)
            let _ = notes.delivered(NOTICE_WITHIN);
            drop(done);
        });
    }

    /// A click on a notice while Viewer runs: reveals what its receipt
    /// names, as `--show-saved` does.
    fn note_event(&mut self, event: NoteEvent) {
        match event {
            NoteEvent::Action { id, key, .. } if key == "default" || key == "show" => {
                if let Some((_, receipt)) = self.save_all.noted.iter().find(|(n, _)| *n == id) {
                    show_saved_held(receipt.clone(), olo_kit::expect_window());
                }
            }
            NoteEvent::Closed { id } => self.save_all.noted.retain(|(n, _)| *n != id),
            _ => {}
        }
    }

    /// `--show-saved=RECEIPT` (and nothing else with it): what a notice's
    /// Show in Tracker runs. Shows what the receipt names; opens no file
    /// and no panel. Whether the arguments were one.
    pub(crate) fn show_saved_args(&mut self, args: &[String]) -> bool {
        if !args.iter().any(|a| a.starts_with("--show-saved")) {
            return false;
        }
        // (Held while the worker runs: a Viewer started for this alone
        // ends once it has gone, as one with no window does.)
        let hold = olo_kit::expect_window();
        match olo_protocol::notifications::saved_receipt(args) {
            Some(receipt) => show_saved_held(receipt.to_owned(), hold),
            None => drop(hold),
        }
        true
    }
}

/// Reveals what `receipt` names, on a worker, with Viewer held running by
/// `hold` until Tracker has been asked, `NOTICE_WITHIN` at most: a notice
/// clicked as the last window goes, or a Viewer started for this alone,
/// ends after, and never runs on for a Tracker that doesn't answer.
fn show_saved_held(receipt: String, hold: olo_kit::ExpectedWindow) {
    let (done, ended) = mpsc::channel::<()>();
    #[cfg(test)]
    tests_seam::timed(done.clone());
    std::thread::spawn(move || {
        let _ = ended.recv_timeout(NOTICE_WITHIN);
        drop(hold);
    });
    std::thread::spawn(move || {
        show_saved(&receipt);
        let _ = done.send(());
    });
}

/// Reveals what `receipt` still shows in Tracker, with one request, or
/// asks nothing when nothing is left.
fn show_saved(receipt: &str) {
    let shown = receipt::still_there(STATE, receipt);
    #[cfg(test)]
    return tests_seam::revealed(shown);
    #[cfg(not(test))]
    if !shown.is_empty()
        && let Err(error) = olo_kit::tracker::reveal(&shown)
    {
        tracing::warn!(%error, "Viewer couldn't show its saved files in Tracker");
    }
}

/// The question's rows settled, on a worker, in the list's order: each
/// new file's name free on the disk and given to no other row, then the
/// question opened.
fn settle(turn: Turn, leaving: Leaving, rows: Vec<(u64, Row)>, looper: Option<olo_kit::LooperHandle>) {
    #[cfg(test)]
    let _settled = tests_seam::Settled;
    // Every row's own file is promised first: no copy takes a name a row
    // saves in place.
    let mut promised: Vec<PathBuf> = rows.iter().map(|(_, r)| r.path.clone()).collect();
    let mut goes = Vec::new();
    for (_, row) in &rows {
        let to = match row.kind {
            RowKind::InPlace => Ok(row.path.clone()),
            RowKind::Copy => save_folder::free_name(&copy_name(&row.path), &promised),
            RowKind::Video => save_folder::free_name_from(video_edit::edited_names(&row.path, "mp4").take(video_edit::NAMES_TRIED), |path| promised.iter().any(|p| p == path)),
        }
        .map_err(|e| save_folder::name_error(row.path.parent().unwrap_or(&row.path), &e));
        if row.kind != RowKind::InPlace
            && let Ok(to) = &to
        {
            promised.push(to.clone());
        }
        goes.push(to);
    }
    let promised: Arc<[PathBuf]> = promised.into();
    let mut plans = BTreeMap::new();
    let mut docs = Vec::new();
    let mut copies = Vec::new();
    let mut videos = 0;
    for ((id, row), to) in rows.iter().zip(goes) {
        let shown = match (&to, row.kind) {
            (Err(why), _) => Goes::To(why.clone().into()),
            (Ok(path), RowKind::InPlace) => Goes::InPlace(path.clone()),
            (Ok(path), RowKind::Copy) => {
                copies.push(row);
                Goes::Beside(path.clone())
            }
            (Ok(path), RowKind::Video) => {
                videos += 1;
                Goes::Beside(path.clone())
            }
        };
        docs.push(UnsavedDoc { id: *id, name: row.name.clone().into(), goes: shown, bytes: None });
        plans.insert(*id, Plan { kind: row.kind, path: row.path.clone(), to, promised: promised.clone() });
    }
    let note = note(&copies, videos);
    // (The plans reach the hub before the question can ask for a row.)
    to_hub(ToHub::Act(ActWord::Plans(turn, plans)));
    let Some(looper) = looper else { return to_hub(ToHub::Act(ActWord::Question(turn, SaveAllEvent::Done(olo_kit::widgets::SaveAllAnswer::Cancelled), None))) };
    // (Worded holding nothing: the usual folders' names are read from
    // the disk, which may be slow to answer, and a Log Out given up
    // meanwhile leaves Viewer free to end with its windows.)
    #[cfg(test)]
    tests_seam::wording();
    let worded = WordedSaveAll::new(SaveAll { app: "Viewer", leaving, kind: Kind::Files, docs, folder: None, note });
    // (Held from just before the question opens until the hub hears its
    // last word, if the act still waits for it; given up meanwhile, or
    // Viewer ending, nothing is asked.)
    let (tx, held) = mpsc::channel();
    to_hub(ToHub::Act(ActWord::Opening(turn, tx)));
    let Ok(hold) = held.recv() else { return };
    let hold = std::sync::Mutex::new(Some(hold));
    let app = olo_kit::app_messenger(looper, move |event| {
        let hold = if matches!(event, SaveAllEvent::Save(_)) { None } else { hold.lock().unwrap_or_else(|e| e.into_inner()).take() };
        ToHub::Act(ActWord::Question(turn, event, hold))
    });
    let question = worded.open(app);
    #[cfg(test)]
    tests_seam::asked(turn, question.clone());
    to_hub(ToHub::Act(ActWord::Asked(turn, question)));
    #[cfg(test)]
    tests_seam::asked_told();
}

/// What a row of the question of `turn`, saved as `kind`, came to, told
/// to the question by its `report`, on whichever thread has it. A new
/// file it made is the notification's, and the hub hears of it first.
pub(crate) fn end_row(turn: Turn, report: Report, kind: RowKind, end: RowEnd) {
    match end {
        RowEnd::Saved(at, identity) => {
            if kind != RowKind::InPlace
                && let Some(identity) = identity
            {
                to_hub(ToHub::Act(ActWord::Wrote(turn, at.clone(), identity)));
            }
            report.saved(at);
        }
        RowEnd::Failed(words) => report.failed_as(words),
        RowEnd::Left => report.left(),
    }
}

/// The name a picture's PNG copy starts from, “NAME copy.png”: the next
/// are “NAME copy 2.png” and on.
pub(crate) fn copy_name(path: &Path) -> PathBuf {
    // (The name's own bytes, whatever their encoding.)
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(" copy.png");
    path.with_file_name(name)
}

/// Why some rows go beside their files, said once for all of them: the
/// pictures saved as PNG, then the videos exported.
fn note(copies: &[&Row], videos: usize) -> Option<olo_kit::SharedString> {
    let pictures = match copies {
        [] => None,
        // (The format by its ending, as people know it: “HEIC”.)
        [one] => Some(olo_kit::tr!("Viewer can’t write {}, so that picture is saved beside the original as the PNG shown.", format_of(&one.path))),
        several => Some(olo_kit::words::count(
            several.len() as u64,
            "Viewer can’t write 1 picture in its original format, so it is saved beside the original as the PNG shown.",
            "Viewer can’t write {n} pictures in their original format, so they are saved beside the originals as the PNGs shown.",
        )),
    };
    let videos = (videos > 0).then(|| {
        olo_kit::words::count(videos as u64, "The edited video is exported beside the original as the MP4 shown.", "The {n} edited videos are exported beside the originals as the MP4s shown.")
    });
    match (pictures, videos) {
        (Some(p), Some(v)) => Some(format!("{p} {v}").into()),
        (p, v) => p.or(v).map(Into::into),
    }
}

/// A picture's format as its name's ending says it, in capitals.
fn format_of(path: &std::path::Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_default()
}

impl Doc {
    /// What the act asks of this window.
    pub(crate) fn act_message(&mut self, word: ToWindow<At, Plan>, cx: &mut Cx<Self>) {
        match word {
            ToWindow::Count(turn) => self.act_count(turn, cx),
            ToWindow::AskOne(turn, leaving) => self.act_ask_one(turn, leaving, cx),
            ToWindow::PutAway => self.act_put_away(cx),
            ToWindow::Forward => self.act_forward(cx),
            ToWindow::Save(turn, report, plan) => self.act_save(turn, report, plan, cx),
            ToWindow::CloseIf { turn, token, discard } => self.act_close_if(turn, token, discard, cx),
            // (The export shows its own progress.)
            ToWindow::Waits(_) => {}
            // (Still where its count found it, export and all, with no
            // write, copy or export under way, as its count waits for
            // them: watched from there.)
            ToWindow::Watch(Some((turn, at))) => {
                let still = self.at(cx) == at && !self.under_way();
                self.act_watch = still.then_some(at);
                to_hub(ToHub::Act(ActWord::Watching(turn, self.id, still)));
            }
            ToWindow::Watch(None) => self.act_watch = None,
        }
    }

    /// Changed with unsaved edits since Viewer agreed to end the session
    /// (`ToWindow::Watch`), or a save, a copy or a video's export
    /// started, which its count would have waited for: the act withdraws
    /// the agreement. (Looked at as the window is drawn, which a change
    /// makes it be, and as a write, a copy or an export starts, drawn or
    /// not.)
    pub(crate) fn check_watch(&mut self, cx: &olo_kit::WindowCx) {
        // Upgrades check even between the start of a write and the next draw.
        self.busy_said.store(self.busy(cx), std::sync::atomic::Ordering::Relaxed);
        let Some(watched) = &self.act_watch else { return };
        if self.under_way() || (self.at(cx) != *watched && self.dirty(cx)) {
            self.act_watch = None;
            to_hub(ToHub::Act(ActWord::Withdrew(self.id)));
        }
    }

    /// A write, a copy or a video's export under way: what an act's count
    /// waits for.
    fn under_way(&self) -> bool {
        self.writes_pending() || self.copying.is_some() || self.video_edit.as_ref().is_some_and(|e| e.exporting.is_some())
    }

    /// The act is over: what it asked and isn't done is let go. A row
    /// being saved finishes.
    pub(crate) fn act_over(&mut self) {
        if !matches!(self.act, Some(ActHere::Saving { .. } | ActHere::Exporting(_))) {
            self.act = None;
        }
        self.count_owed = None;
        self.act_waits = None;
        // (A Save As panel still up is the person's now.)
        self.act_panel = None;
    }

    /// What the window is at now.
    fn at(&self, cx: &olo_kit::WindowCx) -> At {
        let edits = match (&self.video_edit, &self.edit, &self.content) {
            (Some(e), _, _) => AtEdits::Video { now: e.now.clone(), exported: e.is_exported(&e.now), exporting: e.exporting.is_some() },
            (_, Some(e), _) => AtEdits::Picture(e.editor.ops().to_vec()),
            (_, _, Content::Pdf(v)) => AtEdits::Pdf(v.read(cx).question_edits()),
            _ => AtEdits::None,
        };
        At { load: self.load_id, path: self.path.clone(), saved: self.saved_revision, edits }
    }

    /// How its edits would be saved.
    fn row_kind(&self) -> RowKind {
        if self.video_edit.is_some() {
            RowKind::Video
        } else if self.edit.is_some() && !is_pdf(&self.path) && edit::save_format(&self.path).is_none() {
            RowKind::Copy
        } else {
            RowKind::InPlace
        }
    }

    /// The act's count: answered at once when idle, else once the writes
    /// under way have ended (`count_owed`). A row being written meanwhile,
    /// for an act this one took over from, keeps its report: what the
    /// write comes to is still said in that act's question.
    fn act_count(&mut self, turn: Turn, cx: &mut Cx<Self>) {
        if self.writes_pending() || self.copying.is_some() {
            if !matches!(self.act, Some(ActHere::Saving { .. } | ActHere::Exporting(_))) {
                self.act = None;
            }
            self.count_owed = Some(turn);
            return;
        }
        self.count_owed = None;
        if matches!(self.act, Some(ActHere::Asking(_))) {
            self.act = None;
        }
        let video_asking = self.video_edit.as_ref().is_some_and(|e| e.has_question());
        let exporting = self.video_edit.as_ref().filter(|e| e.exporting.is_some()).map(|e| e.id());
        let finishing = exporting.is_some();
        // (The act waits for that editor's export: it hears when that one
        // ends, or the editor goes.)
        if exporting.is_some() {
            self.act_waits = exporting;
        }
        let count = Count {
            token: self.at(cx),
            unsaved: self.dirty(cx),
            asking: self.save_question.is_some() || self.act_panel_open() || video_asking,
            finishing,
            row: Row { name: file_name(&self.path), path: self.path.clone(), kind: self.row_kind() },
        };
        to_hub(ToHub::Act(ActWord::Counted(turn, self.id, count)));
    }

    /// The export of editor `editor` has ended (`ok`: it went through), or
    /// that editor has gone (`ok`, so the act counts the window again): the
    /// act, if it waits for that one, hears. An older editor's export
    /// ending is no word on the one the act counted.
    pub(crate) fn act_export_done(&mut self, editor: u64, ok: bool) {
        if self.act_waits == Some(editor) {
            self.act_waits = None;
            to_hub(ToHub::Act(ActWord::Finished(self.id, ok)));
        }
    }

    /// Another file is shown now: what the act asked about the one before
    /// is answered. A row being saved is left (a row being exported ends
    /// as its export does), a question about it or a close waiting on it
    /// gives way to a count of this one, and a count owed is made once
    /// this window is idle (`act_idle`).
    pub(crate) fn act_document_changed(&mut self, cx: &mut Cx<Self>) {
        match self.act.take() {
            Some(ActHere::Saving { report, .. }) => report.left(),
            Some(ActHere::Exporting(_)) => {}
            Some(ActHere::Asking(turn)) => {
                self.act_put_away(cx);
                self.act_one(turn, OneWord::Changed);
            }
            Some(ActHere::CloseAfter(turn, _)) => to_hub(ToHub::Act(ActWord::Kept(turn, self.id, false))),
            None => {}
        }
    }

    /// Whether the Save As panel opened for the act's question is up.
    fn act_panel_open(&self) -> bool {
        self.act_panel.as_ref().is_some_and(|panel| panel.is_open())
    }

    /// The writes have ended: a count that waited for them is answered.
    pub(crate) fn act_idle(&mut self, cx: &mut Cx<Self>) {
        if let Some(turn) = self.count_owed
            && !self.writes_pending()
            && self.copying.is_none()
        {
            self.act_count(turn, cx);
        }
    }

    /// Its own question put away, as if cancelled: the act asks about it
    /// with the rest.
    fn act_put_away(&mut self, cx: &mut Cx<Self>) {
        if let Some(question) = self.save_question.take() {
            question.window.close(cx);
        }
        if let Some(panel) = self.act_panel.take() {
            panel.close();
        }
        if let Some(e) = &mut self.video_edit {
            e.put_question_away(cx);
        }
    }

    /// The act was asked for again: its question about this window comes
    /// forward.
    fn act_forward(&mut self, cx: &mut Cx<Self>) {
        cx.activate_window();
        if let Some(question) = &self.save_question {
            question.window.with(cx, |cx| cx.activate_window());
        } else if let Some(panel) = self.act_panel.as_ref().filter(|panel| panel.is_open()) {
            // (Its Save As panel, if it is still up.)
            panel.with(|cx| cx.activate_window());
        } else if let Some(e) = &self.video_edit {
            e.raise_question(cx);
        }
    }

    /// The act's word for its question about this window.
    pub(crate) fn act_one(&mut self, turn: Turn, word: OneWord) {
        if matches!(self.act, Some(ActHere::Asking(t)) if t == turn) {
            self.act = None;
        }
        to_hub(ToHub::Act(ActWord::One(turn, self.id, word)));
    }

    /// The act's one unsaved file: its own question, in the act's words
    /// (“before quitting?”, “before closing?”). A video's is the editor's
    /// own question about stopping without exporting.
    fn act_ask_one(&mut self, turn: Turn, leaving: Leaving, cx: &mut Cx<Self>) {
        self.act_put_away(cx);
        // (Saved, or busy with a save of its own since it was counted: the
        // act counts again.)
        let exporting = self.video_edit.as_ref().is_some_and(|e| e.exporting.is_some());
        if self.writes_pending() || exporting || !self.dirty(cx) {
            return self.act_one(turn, OneWord::Saved);
        }
        cx.activate_window();
        self.act = Some(ActHere::Asking(turn));
        if self.video_edit.is_some() {
            return self.ask_video_for_act(turn, cx);
        }
        let Some(revision) = self.question_revision(cx) else { return self.act_one(turn, OneWord::Ended) };
        let (doc, id, name) = (cx.view_ref(), self.next_save_question, file_name(&self.path));
        self.next_save_question += 1;
        let window = ask_to_save(cx, "Viewer", &name, leaving, move |choice, cx| {
            let choice = *choice;
            doc.update(cx, move |d, cx| {
                let Some(question) = d.save_question.take_if(|question| question.id == id) else { return };
                match choice {
                    // (Changed while it asked: the act asks again about it
                    // as it is now.)
                    Some(Unsaved::DontSave) if !d.revision_is_current(&question.revision, cx) => d.act_one(turn, OneWord::Changed),
                    Some(Unsaved::DontSave) => d.act_one(turn, OneWord::DontSave),
                    // (The act counts again once it is written; a Save As
                    // panel cancelled, or a write failed, ends it.)
                    Some(Unsaved::Save) => d.save(After::Act(turn), cx),
                    None => d.act_one(turn, OneWord::Ended),
                }
            })
        });
        match window {
            Some(window) => self.save_question = Some(crate::SaveQuestion { id, window, after: After::Act(turn), revision }),
            None => self.act_one(turn, OneWord::Ended),
        }
    }

    /// A row of the question: saved as its plan says, or left when the
    /// window shows another file now, has nothing unsaved or is busy.
    fn act_save(&mut self, turn: Turn, report: Report, plan: Plan, cx: &mut Cx<Self>) {
        if self.writes_pending() || self.copying.is_some() || !self.dirty(cx) || self.path != plan.path || self.row_kind() != plan.kind || self.act.is_some() {
            return report.left();
        }
        let to = match &plan.to {
            Ok(to) => to.clone(),
            Err(why) => return report.failed_as(why.clone()),
        };
        if plan.kind == RowKind::Video {
            return self.export_row(turn, report, to, plan, cx);
        }
        let stop = report.stop_check();
        let stop: edit::Stop = Box::new(move || stop.stopped());
        let put = match plan.kind {
            // (Only over the file read or last written here.)
            RowKind::InPlace => self.read_as.map_or(Put::OverRead, Put::OverOnly),
            _ => Put::New { base: copy_name(&plan.path), promised: plan.promised.clone() },
        };
        let id = match (&mut self.edit, &self.content) {
            (Some(e), _) => e.editor.save_put(self.path.clone(), to, e.editor.ops().to_vec(), put, Some(stop)),
            (None, Content::Pdf(v)) if v.read(cx).editable => {
                let model = v.update(cx, |v, cx| v.edits_to_save(cx));
                v.update(cx, |v, _| v.save_put(to, model, false, put, Some(stop)))
            }
            _ => return report.failed_as(olo_kit::words::tr("This PDF can’t be edited, so it can’t be saved.")),
        };
        match id {
            Ok(id) => {
                self.writing = Some(PendingSave { id, target: SaveTarget::Row });
                self.act = Some(ActHere::Saving { turn, report, plan });
                // (An agreement to end the session given since is
                // withdrawn now, the window drawn or not.)
                self.check_watch(cx);
                cx.invalidate();
            }
            Err(why) => report.failed_as(olo_kit::tr!("It couldn’t be written ({}).", why)),
        }
    }

    /// Whether write `id` is a row's.
    pub(crate) fn row_write(&self, id: u64) -> bool {
        self.writing.as_ref().is_some_and(|w| w.id == id && matches!(w.target, SaveTarget::Row))
    }

    /// A row's write is done: `at`, as it was written.
    pub(crate) fn row_saved(&mut self, at: PathBuf, identity: Option<Identity>) {
        // (As in `row_failed`: only the row's own act is taken.)
        let Some(ActHere::Saving { turn, report, plan }) = self.act.take_if(|a| matches!(a, ActHere::Saving { .. })) else { return };
        end_row(turn, report, plan.kind, RowEnd::Saved(at, identity));
    }

    /// A row's write failed, for `why` (`reason` where nothing says why).
    pub(crate) fn row_failed(&mut self, why: Option<SaveWhy>, reason: String) {
        // (Only the row's own act is taken. A count owed meanwhile is
        // answered once the window is idle: `act_idle`.)
        let Some(ActHere::Saving { report, .. }) = self.act.take_if(|a| matches!(a, ActHere::Saving { .. })) else { return };
        let name = file_name(&self.path);
        // (Worded on a worker: the words name the usual folders and a
        // network's disk by its mount, read from the system.)
        std::thread::spawn(move || match why {
            Some(SaveWhy::Unfinished { displaced, back, elsewhere }) => report.failed_as(crate::unfinished(&name, &displaced, back, elsewhere.as_deref())),
            Some(SaveWhy::Io(at, error)) => report.failed(&at, &error),
            Some(SaveWhy::Changed) => report.failed_because(Reason::ChangedOutside),
            Some(SaveWhy::NoSafeWay) => report.failed_because(Reason::NoSafeNewFile),
            Some(SaveWhy::Stopped) => report.left(),
            Some(SaveWhy::Unmade(words)) => report.failed_as(olo_kit::tr!("It couldn’t be written ({}).", words)),
            None => report.failed_as(olo_kit::tr!("It couldn’t be written ({}).", reason)),
        });
    }

    /// Closed at `token`: with its edits when `discard`, else only with
    /// none. One with an export under way closes once it has ended well;
    /// changed since, it stays and the act counts again.
    fn act_close_if(&mut self, turn: Turn, token: At, discard: bool, cx: &mut Cx<Self>) {
        if self.at(cx) != token || self.writes_pending() || self.copying.is_some() {
            return to_hub(ToHub::Act(ActWord::Kept(turn, self.id, false)));
        }
        if let Some(e) = self.video_edit.as_ref().filter(|e| e.exporting.is_some()) {
            self.act = Some(ActHere::CloseAfter(turn, e.id()));
            return;
        }
        if self.dirty(cx) && !discard {
            return to_hub(ToHub::Act(ActWord::Kept(turn, self.id, false)));
        }
        self.act = None;
        self.retire_video_editor(cx);
        if let Some(question) = self.save_question.take() {
            question.window.close(cx);
        }
        // (The hub hears as the window goes: `window_closing`.)
        cx.close_window();
    }

    /// The export of editor `editor` has ended: a window the act asked to
    /// close once it had closes if nothing newer is unsaved, and stays for
    /// the act's next count if it failed, was cancelled or was edited
    /// again. An export of an editor gone before is no word on another's.
    pub(crate) fn act_export_ended(&mut self, editor: u64, cx: &mut Cx<Self>) {
        let Some(ActHere::CloseAfter(turn, waited)) = self.act else { return };
        if waited != editor {
            return;
        }
        self.act = None;
        if self.dirty(cx) || self.writes_pending() {
            return to_hub(ToHub::Act(ActWord::Kept(turn, self.id, false)));
        }
        self.retire_video_editor(cx);
        cx.close_window();
    }
}

/// What tests see of the question and the notice, which a test never
/// sends to the notifications centre or Tracker.
#[cfg(test)]
pub(crate) mod tests_seam {
    use std::{
        path::PathBuf,
        sync::{Mutex, mpsc},
    };

    use olo_kit::{WindowHandle, notify::Note, widgets::SaveAllQuestion};

    type Sink<T> = Mutex<Option<mpsc::Sender<T>>>;

    pub static ASKED: Sink<WindowHandle<SaveAllQuestion>> = Mutex::new(None);
    /// The turn each question is asked for, as it opens.
    pub static TURNS: Sink<olo_kit::save_all::Turn> = Mutex::new(None);
    /// Told once a question's handle is on its way to the hub, after any
    /// hold ([`hold_asked`]).
    pub static ASKED_TOLD: Sink<()> = Mutex::new(None);
    pub static NOTED: Sink<(Note, Option<String>)> = Mutex::new(None);
    pub static REVEALED: Sink<Vec<PathBuf>> = Mutex::new(None);
    /// Each notice's id, as it is shown, before the hub hears more of it
    /// (held while a test holds it: [`hold_shown`]).
    pub static SHOWN: Sink<olo_kit::notify::NoteId> = Mutex::new(None);
    /// What Viewer answered the session's end, as app_server hears it.
    pub static ANSWERED: Sink<olo_kit::SessionEndAnswer> = Mutex::new(None);
    /// Told as a question is about to be worded, its rows' names found,
    /// before the usual folders' names are read (held while a test holds
    /// it: [`hold_wording`]).
    pub static WORDING: Sink<()> = Mutex::new(None);
    /// Told as the worker that settles a question's rows ends, whether
    /// it asked or not.
    pub static SETTLED: Sink<()> = Mutex::new(None);
    /// Told as a Show in Tracker a test holds is reached ([`hold_reveal`]).
    pub static REVEALING: Sink<()> = Mutex::new(None);
    /// Told once a notice no longer keeps Viewer running.
    pub static LET_GO: Sink<()> = Mutex::new(None);

    fn send<T>(sink: &Sink<T>, value: T) {
        if let Some(to) = sink.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = to.send(value);
        }
    }

    /// The question for `turn` is open. Its handle goes to the hub after
    /// this, held first while a test holds it ([`hold_asked`]).
    pub fn asked(turn: olo_kit::save_all::Turn, question: WindowHandle<SaveAllQuestion>) {
        send(&TURNS, turn);
        send(&ASKED, question);
        let held = ASKED_HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(go) = held {
            let _ = go.recv();
        }
    }

    pub fn asked_told() {
        send(&ASKED_TOLD, ());
    }

    static ASKED_HELD: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

    /// The next question's handle held from the hub until the sender is
    /// told, or dropped: a question open and answered before Viewer's act
    /// has it.
    pub fn hold_asked() -> mpsc::Sender<()> {
        let (go, held) = mpsc::channel();
        *ASKED_HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
        go
    }

    pub fn answered(answer: olo_kit::SessionEndAnswer) {
        send(&ANSWERED, answer);
    }

    /// A question is about to be worded: told to [`WORDING`], then held
    /// while a test holds it.
    pub fn wording() {
        send(&WORDING, ());
        let held = WORDING_HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(go) = held {
            let _ = go.recv();
        }
    }

    static WORDING_HELD: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

    /// The next question held before it is worded (a usual folder on a
    /// disk that is slow to answer), until the sender is told, or
    /// dropped.
    pub fn hold_wording() -> mpsc::Sender<()> {
        let (go, held) = mpsc::channel();
        *WORDING_HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
        go
    }

    /// Says [`SETTLED`] as the worker that settles a question's rows
    /// ends.
    pub struct Settled;

    impl Drop for Settled {
        fn drop(&mut self) {
            send(&SETTLED, ());
        }
    }

    /// The waits Viewer bounds by its clock ([`super::NOTICE_WITHIN`]),
    /// each told its time is up by [`time_up`].
    static TIMED: Mutex<Vec<mpsc::Sender<()>>> = Mutex::new(Vec::new());

    /// A wait bounded by Viewer's clock, told by `up` when [`time_up`]
    /// is said.
    pub fn timed(up: mpsc::Sender<()>) {
        TIMED.lock().unwrap_or_else(|e| e.into_inner()).push(up);
    }

    /// Every wait bounded by Viewer's clock so far ends as if its time
    /// were up: what the clock would do, in a test that can't wait for
    /// it. Each is told once, and none is kept after.
    pub fn time_up() {
        for up in std::mem::take(&mut *TIMED.lock().unwrap_or_else(|e| e.into_inner())) {
            let _ = up.send(());
        }
    }

    pub fn let_go() {
        send(&LET_GO, ());
    }

    pub fn noted(note: Note, receipt: Option<String>) {
        send(&NOTED, (note, receipt));
    }

    /// The notice `id` is shown: told to [`SHOWN`], then held while a
    /// test holds it.
    pub fn shown(id: olo_kit::notify::NoteId) {
        send(&SHOWN, id);
        let held = SHOWN_HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(go) = held {
            let _ = go.recv();
        }
    }

    static SHOWN_HELD: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

    /// The next notice's worker held once it is shown, until the sender
    /// is told, or dropped.
    pub fn hold_shown() -> mpsc::Sender<()> {
        let (go, held) = mpsc::channel();
        *SHOWN_HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
        go
    }

    /// What Tracker is asked to show. Held first when a test holds it
    /// ([`hold_reveal`]), as a Tracker that hasn't answered yet: until the
    /// test lets go, or ends and drops its sender, which its own hang
    /// guard sees to.
    pub fn revealed(shown: Vec<PathBuf>) {
        let held = REVEAL_HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(go) = held {
            send(&REVEALING, ());
            let _ = go.recv();
        }
        send(&REVEALED, shown);
    }

    static REVEAL_HELD: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

    /// The next Show in Tracker held until the sender is told, or
    /// dropped.
    pub fn hold_reveal() -> mpsc::Sender<()> {
        let (go, held) = mpsc::channel();
        *REVEAL_HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
        go
    }

    /// Hears what `sink` is told from now on.
    pub fn hear<T>(sink: &Sink<T>) -> mpsc::Receiver<T> {
        let (to, from) = mpsc::channel();
        *sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(to);
        from
    }
}
