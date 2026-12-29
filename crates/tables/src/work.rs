//! Keep the previous sheet visible until a worker returns a complete revision.
//! Results from an earlier calculation can never update the current sheet.

use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    ClipboardItem, Cx, Messenger, clipboard,
    file_panel::{self, FilePanel, PanelResult},
    files::Identity,
    point, px,
    widgets::{Leaving, Unsaved, ask_to_save},
};

use crate::{
    Message, Workspace,
    formula::{self, Results},
    sheet::{Cell, Document, Selection, Sheet},
    storage,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Intent {
    Stay,
    Close,
    New,
    Open,
}

pub(super) enum Done {
    Opened(PathBuf, Sheet, Identity),
    Restored(Sheet),
    Saved(PathBuf, Identity, Intent),
    Panel(Box<FilePanel>, Option<Intent>),
    Copied(String, bool),
    Changed(Sheet, Selection, &'static str),
}

pub(super) enum Event {
    Decided(Intent, Option<Unsaved>),
    Panel(Option<Intent>, PanelResult, Option<Identity>),
    Progress(u64, usize),
    Finished(u64, Result<Done, String>),
    Results(u64, Results),
    Paste(u64, Option<(String, Option<Cell>)>),
    Copied(u64, bool),
}

pub(super) struct Job {
    id: u64,
    pub label: &'static str,
    pub progress: usize,
    saving: bool,
    stop: Arc<AtomicBool>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Progress {
    id: u64,
    stop: Arc<AtomicBool>,
    send: Messenger<Message>,
    last: Instant,
}

impl Progress {
    pub fn tick(&mut self, count: usize) -> Result<(), String> {
        if self.stop.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        if self.last.elapsed() >= Duration::from_millis(125) {
            self.send.send(Message(Event::Progress(self.id, count)));
            self.last = Instant::now();
        }
        Ok(())
    }
}

impl Workspace {
    fn job(&mut self, label: &'static str, cx: &mut Cx<Self>) -> (Job, Progress) {
        self.serial += 1;
        let id = self.serial;
        let stop = Arc::new(AtomicBool::new(false));
        cx.invalidate();
        (Job { id, label: olo_kit::words::tr(label), progress: 0, saving: false, stop: stop.clone() }, Progress { id, stop, send: cx.messenger(), last: Instant::now() })
    }

    fn lock_fields(&self, cx: &mut Cx<Self>) {
        for field in [&self.location, &self.editor] {
            field.update(cx, |field, cx| field.set_enabled(!self.locked(), cx));
        }
        cx.invalidate();
    }

    pub(super) fn work(&mut self, label: &'static str, cx: &mut Cx<Self>, run: impl FnOnce(&mut Progress) -> Result<Done, String> + Send + 'static) {
        let (job, mut progress) = self.job(label, cx);
        let id = job.id;
        self.job = Some(job);
        self.lock_fields(cx);
        cx.work(move || run(&mut progress), move |result| Message(Event::Finished(id, result)));
    }

    pub(super) fn recalculate(&mut self, cx: &mut Cx<Self>) {
        self.generation += 1;
        self.calculating = None;
        self.results = Results::new();
        cx.invalidate();
        if self.document.sheet.formulas.is_empty() {
            return;
        }
        let (job, mut progress) = self.job("Calculating…", cx);
        let id = job.id;
        let stop = job.stop.clone();
        let sheet = self.document.sheet.clone();
        self.calculating = Some(job);
        cx.work(
            move || {
                formula::calculate(&sheet, &stop, |n| {
                    let _ = progress.tick(n);
                })
            },
            move |results| Message(Event::Results(id, results)),
        );
    }

    pub(super) fn stop(&mut self, cx: &mut Cx<Self>) {
        if self.restoring.is_some() {
            return;
        }
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Relaxed);
            // A rename may have won the race with Stop. Wait for the
            // file identity only then. All other replies can be ignored.
            if !job.saving {
                self.job = None;
                self.lock_fields(cx);
                self.focus.focus(cx);
            }
            self.abandon_close(cx);
        } else {
            self.calculating = None;
            self.generation += 1;
        }
        cx.invalidate();
    }

    pub(super) fn abandon_close(&mut self, cx: &mut Cx<Self>) {
        if std::mem::take(&mut self.closing) {
            cx.cancel_deferred_close();
        }
    }

    pub(super) fn leave(&mut self, next: Intent, cx: &mut Cx<Self>) {
        if !self.dirty(cx) {
            return self.then(next, cx);
        }
        let leaving = if next == Intent::Close { Leaving::Closing } else { Leaving::MovingOn };
        let send = cx.messenger();
        self.dialog = ask_to_save(cx, "Tables", &self.name(), leaving, move |answer, _| {
            send.send(Message(Event::Decided(next, *answer)));
        })
        .is_some();
        if !self.dialog {
            self.abandon_close(cx);
        }
        self.lock_fields(cx);
    }

    fn then(&mut self, next: Intent, cx: &mut Cx<Self>) {
        match next {
            Intent::Stay => {}
            Intent::New => self.replace(Sheet::default(), None, cx),
            Intent::Open => self.panel(None, cx),
            Intent::Close => {
                self.approved = true;
                cx.request_close();
            }
        }
    }

    /// Tracker opens a fresh window for each CSV file.
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        if !self.locked()
            && !self.dirty(cx)
            && let Some(path) = files.into_iter().next()
        {
            self.open(path, cx);
        }
    }

    fn open(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        self.work("Opening…", cx, move |progress| {
            let (sheet, stamp) = storage::open(&path, &mut |n| progress.tick(n))?;
            Ok(Done::Opened(path, sheet, stamp))
        });
    }

    fn panel(&mut self, saving: Option<Intent>, cx: &mut Cx<Self>) {
        let folder = self.file.as_ref().and_then(|(path, _)| path.parent()).map(PathBuf::from);
        let name = self.name();
        self.work("Choosing a file…", cx, move |_| {
            let folder = folder.or_else(olo_xdg::home_dir).unwrap_or_else(|| PathBuf::from("/"));
            let panel = if saving.is_some() {
                FilePanel::save(folder, name).message(olo_kit::words::tr("Tables saves formulas in the CSV file. Other programs may evaluate them."))
            } else {
                FilePanel::open(folder).types(&["csv"])
            };
            Ok(Done::Panel(Box::new(panel), saving))
        });
    }

    pub(super) fn save(&mut self, save_as: bool, next: Intent, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            self.abandon_close(cx);
            return;
        }
        if !save_as && let Some((path, id)) = self.file.clone() {
            self.write(path, Some(id), next, cx);
        } else {
            self.panel(Some(next), cx);
        }
    }

    fn write(&mut self, path: PathBuf, expected: Option<Identity>, next: Intent, cx: &mut Cx<Self>) {
        let sheet = self.document.sheet.clone();
        self.work("Saving…", cx, move |progress| {
            let id = storage::save(&path, expected, &sheet, &mut |n| progress.tick(n))?;
            Ok(Done::Saved(path, id, next))
        });
        if let Some(job) = &mut self.job {
            job.saving = true;
        }
    }

    fn replace(&mut self, sheet: Sheet, file: Option<(PathBuf, Identity)>, cx: &mut Cx<Self>) {
        self.document = Document::open(sheet, false);
        self.file = file;
        self.set_selection(Selection::default(), cx);
        self.recalculate(cx);
        self.focus.focus(cx);
    }

    fn restored(&mut self, sheet: Sheet, cx: &mut Cx<Self>) {
        let Some(state) = self.restoring.take() else { return };
        self.document = Document::open(sheet, state["dirty"].as_bool().unwrap_or(true));
        self.file = serde_json::from_value::<(Vec<u8>, Identity)>(state["file"].clone()).ok().map(|(bytes, stamp)| (PathBuf::from(OsString::from_vec(bytes)), stamp));
        let selection = serde_json::from_value::<Selection>(state["selection"].clone()).ok().filter(|s| s.cursor.valid() && s.anchor.valid()).unwrap_or_default();
        self.set_selection(selection, cx);
        if let Ok([x, y]) = serde_json::from_value::<[f32; 2]>(state["scroll"].clone()) {
            self.scroll.set_offset_once_laid_out(cx, point(px(x), px(y)));
        }
        if let Some(text) = state["editor"].as_str() {
            self.editor.update(cx, |field, cx| field.set_text(text, cx));
        }
        if state["editing"].as_bool() == Some(true) {
            self.editor.focus(cx);
        } else {
            self.focus.focus(cx);
        }
        self.recalculate(cx);
    }

    pub(super) fn copy(&mut self, cut: bool, cx: &mut Cx<Self>) {
        let sheet = self.document.sheet.clone();
        let selection = self.selection;
        self.work("Copying…", cx, move |progress| sheet.copy(selection, &mut |n| progress.tick(n)).map(|text| Done::Copied(text, cut)));
    }

    pub(super) fn paste(&mut self, cx: &mut Cx<Self>) {
        let (job, progress) = self.job("Pasting…", cx);
        self.job = Some(job);
        self.lock_fields(cx);
        clipboard::paste_item(move |item| {
            let cells = item.and_then(|item| {
                let origin = item
                    .metadata()
                    .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                    .and_then(|value| serde_json::from_value::<Cell>(value["olo-tables"].clone()).ok())
                    .filter(|cell| cell.valid());
                item.text().map(|text| (text, origin))
            });
            progress.send.send(Message(Event::Paste(progress.id, cells)));
        });
    }

    pub(super) fn fill(&mut self, down: bool, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let selection = self.selection;
        let mut sheet = self.document.sheet.clone();
        self.work("Filling…", cx, move |progress| {
            sheet.fill(selection, down, &mut |n| progress.tick(n))?;
            Ok(Done::Changed(sheet, selection, if down { "Fill Down" } else { "Fill Right" }))
        });
    }

    pub(super) fn clear(&mut self, label: &'static str, cx: &mut Cx<Self>) {
        let selection = self.selection;
        let mut sheet = self.document.sheet.clone();
        self.work("Clearing…", cx, move |progress| {
            sheet.clear(selection, &mut |n| progress.tick(n))?;
            Ok(Done::Changed(sheet, selection, label))
        });
    }

    fn finished(&mut self, done: Done, cx: &mut Cx<Self>) {
        match done {
            Done::Opened(path, sheet, id) => self.replace(sheet, Some((path, id)), cx),
            Done::Saved(path, id, next) => {
                self.file = Some((path, id));
                self.document.saved();
                self.then(next, cx);
            }
            Done::Restored(sheet) => self.restored(sheet, cx),
            Done::Panel(panel, saving) => {
                let send = cx.messenger();
                let title = if saving.is_some() { "Save As" } else { "Open" };
                self.dialog = file_panel::show_here(cx, title, *panel, move |answer| {
                    send.send(Message(Event::Panel(saving, answer.result, answer.replacing)));
                })
                .is_some();
                if !self.dialog {
                    self.abandon_close(cx);
                }
            }
            Done::Copied(text, false) => clipboard::write(ClipboardItem::new_string_with_json_metadata(text, serde_json::json!({"olo-tables": self.selection.corners().0}))),
            Done::Copied(text, true) => {
                let (job, progress) = self.job("Cutting…", cx);
                self.job = Some(job);
                clipboard::write_then(ClipboardItem::new_string(text), move |accepted| {
                    progress.send.send(Message(Event::Copied(progress.id, accepted)));
                });
            }
            Done::Changed(sheet, selection, label) => {
                self.document.changed(sheet, self.selection, label);
                self.set_selection(selection, cx);
                self.recalculate(cx);
            }
        }
    }

    pub(super) fn receive(&mut self, event: Event, cx: &mut Cx<Self>) {
        match event {
            Event::Decided(next, choice) => {
                self.dialog = false;
                match choice {
                    Some(Unsaved::Save) => self.save(false, next, cx),
                    Some(Unsaved::DontSave) => self.then(next, cx),
                    None => self.abandon_close(cx),
                }
            }
            Event::Panel(saving, answer, expected) => {
                self.dialog = false;
                if let PanelResult::Chosen(path) = answer {
                    if let Some(next) = saving {
                        self.write(path, expected, next, cx);
                    } else {
                        self.open(path, cx);
                    }
                } else {
                    self.abandon_close(cx);
                }
            }
            Event::Progress(id, n) => {
                for job in [&mut self.calculating, &mut self.job].into_iter().flatten() {
                    if job.id == id {
                        job.progress = n;
                        cx.invalidate();
                    }
                }
                return;
            }
            Event::Results(id, results) => {
                if self.calculating.as_ref().is_some_and(|job| job.id == id) {
                    self.calculating = None;
                    self.results = results;
                    self.generation += 1;
                    cx.invalidate();
                }
                return;
            }
            event => {
                let Some(current) = &self.job else { return };
                let id = match &event {
                    Event::Paste(id, _) | Event::Copied(id, _) | Event::Finished(id, _) => *id,
                    _ => return,
                };
                if current.id != id {
                    return;
                }
                let stopped = current.stop.load(Ordering::Relaxed);
                self.job = None;
                match event {
                    Event::Finished(_, Ok(Done::Saved(path, id, _))) if stopped => self.finished(Done::Saved(path, id, Intent::Stay), cx),
                    _ if stopped => self.abandon_close(cx),
                    Event::Finished(_, Ok(done)) => self.finished(done, cx),
                    Event::Finished(_, Err(reason)) => self.problem(&reason, cx),
                    Event::Copied(_, true) => self.clear("Cut", cx),
                    Event::Copied(_, false) => self.problem("The clipboard couldn’t accept the selection. No cells were cleared.", cx),
                    Event::Paste(_, Some((text, from))) => {
                        let mut sheet = self.document.sheet.clone();
                        let origin = self.selection.corners().0;
                        self.work("Pasting…", cx, move |progress| {
                            let selection = sheet.paste(origin, &text, from, &mut |n| progress.tick(n))?;
                            Ok(Done::Changed(sheet, selection, "Paste"))
                        });
                    }
                    _ => {}
                }
            }
        }
        self.lock_fields(cx);
        if !self.locked() {
            if !self.editor.is_focused(cx) && !self.location.is_focused(cx) {
                self.focus.focus(cx);
            }
            if self.closing && !self.approved {
                cx.request_close();
            }
        }
    }
}
