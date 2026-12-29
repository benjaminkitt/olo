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
    widgets::{Leaving, Unsaved, ask_to_save, open_alert},
};

use crate::{
    Message, Workbook, Workspace, clip,
    data::{self, Fill},
    formula::{self, Results},
    import, office, printing,
    sheet::{Cell, Document, Selection},
    storage,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Intent {
    Stay,
    Close,
    New,
    Open,
}

#[derive(Clone)]
pub(super) enum Export {
    Xlsx,
    Ods,
    Csv,
    Pdf(Option<olo_print::panel::Choice>),
}

impl Export {
    fn extension(&self) -> &'static str {
        match self {
            Self::Xlsx => "xlsx",
            Self::Ods => "ods",
            Self::Csv => "csv",
            Self::Pdf(_) => "pdf",
        }
    }
}

#[derive(Clone)]
pub(super) enum Picker {
    Open,
    Save(Intent),
    Export(Export),
    Import,
}

pub(super) struct Output {
    path: PathBuf,
    expected: Option<Identity>,
    data: Vec<u8>,
}

pub(super) enum Done {
    Opened(PathBuf, Workbook, Identity, Vec<String>),
    Restored(Document),
    Saved(PathBuf, Identity, Intent),
    Panel(Box<FilePanel>, Picker),
    Output(Output, Vec<String>),
    Exported,
    Preview(import::Source),
    Edited(Workbook, Selection, &'static str),
    Found(Cell),
    Copied(ClipboardItem, Option<(Workbook, Selection)>),
}

pub(super) enum Event {
    Decided(Intent, Option<Unsaved>),
    Panel(Picker, PanelResult, Option<Identity>),
    Export(Option<Output>),
    Print(Option<olo_print::panel::Choice>),
    Progress(u64, usize),
    Finished(u64, Result<Done, String>),
    Results(u64, Results, Option<crate::geometry::Grid>, Option<crate::chart::Plot>),
    Paste(u64, Option<(&'static str, Vec<u8>)>),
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
    pub stop: Arc<AtomicBool>,
    send: Messenger<Message>,
    last: Instant,
    results: Arc<Results>,
}

impl Progress {
    // A pending edit can change which rows pass the filter. Use the results
    // captured with the committed workbook, or calculate them on this worker.
    fn values(&mut self, book: &Workbook, selection: Option<Selection>) -> Arc<Results> {
        let sheet = book.sheet();
        if !self.results.is_empty() || sheet.formulas.is_empty() {
            return self.results.clone();
        }
        if sheet.layout.filter.is_none()
            && !selection.is_some_and(|s| {
                let (a, b) = s.corners();
                sheet.formulas.range(a..=b).any(|(&at, _)| s.contains(at))
            })
        {
            return self.results.clone();
        }
        let stop = self.stop.clone();
        Arc::new(formula::calculate_book(book, &stop, |n| {
            let _ = self.tick(n);
        }))
    }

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
        (Job { id, label: olo_kit::words::tr(label), progress: 0, saving: false, stop: stop.clone() }, Progress { id, stop, send: cx.messenger(), last: Instant::now(), results: self.results.clone() })
    }

    fn lock_fields(&self, cx: &mut Cx<Self>) {
        for field in [&self.location, &self.editor].into_iter().chain(self.inspector.fields.iter()) {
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

    pub(super) fn edit_book(&mut self, label: &'static str, cx: &mut Cx<Self>, edit: impl FnOnce(&mut Workbook, Selection, &mut Progress) -> Result<Selection, String> + Send + 'static) {
        if !self.commit(cx) {
            return;
        }
        let selection = self.selection;
        let mut book = self.document.book.clone();
        let activity = match label {
            "Clear" => "Clearing…",
            "Fill Down" | "Fill Right" | "Fill Series" => "Filling…",
            "Paste" => "Pasting…",
            _ => label,
        };
        self.work(activity, cx, move |progress| {
            let next = edit(&mut book, selection, progress)?;
            progress.tick(0)?;
            book.measure()?;
            Ok(Done::Edited(book, next, label))
        });
    }

    pub(super) fn recalculate(&mut self, cx: &mut Cx<Self>) {
        self.generation += 1;
        self.calculating = None;
        self.results = Arc::default();
        cx.invalidate();
        let sheet = self.document.sheet();
        self.geometry = crate::geometry::Grid::new(&sheet.layout, None);
        self.plot = None;
        self.inspector.chart = self.inspector.chart.min(sheet.charts.len().saturating_sub(1));
        let chart = self.inspector.chart;
        if sheet.formulas.is_empty() && sheet.layout.filter.is_none() && sheet.charts.is_empty() {
            return;
        }
        let (job, mut progress) = self.job("Calculating…", cx);
        let id = job.id;
        let stop = job.stop.clone();
        let sheet = self.document.book.clone();
        self.calculating = Some(job);
        cx.work(
            move || {
                let results = formula::calculate_book(&sheet, &stop, |n| {
                    let _ = progress.tick(n);
                });
                let active = sheet.sheet();
                let hidden = active.layout.filter.as_ref().map(|filter| crate::data::filtered_rows(active, &results, filter, &stop));
                let geometry = hidden.as_ref().map(|rows| crate::geometry::Grid::new(&active.layout, Some(rows)));
                let plot = active.charts.get(chart).map(|c| crate::chart::Plot::read(active, &results, c, hidden.as_ref(), &stop));
                (results, geometry, plot)
            },
            move |(results, geometry, plot)| Message(Event::Results(id, results, geometry, plot)),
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
            Intent::New => self.replace(Workbook::default(), None, cx),
            Intent::Open => self.panel(Picker::Open, cx),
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
            let (sheet, stamp, notes) = storage::open(&path, &mut |n| progress.tick(n))?;
            Ok(Done::Opened(path, sheet, stamp, notes))
        });
    }

    pub(super) fn panel(&mut self, task: Picker, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let folder = self.file.as_ref().and_then(|(path, _)| path.parent()).map(PathBuf::from);
        let mut name = self.file.as_ref().and_then(|(path, _)| path.file_name()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(self.name()));
        if let Picker::Export(kind) = &task {
            name.set_extension(kind.extension());
        } else if storage::extension(&name) != "csv" || !self.document.book.simple_csv() {
            name.set_extension("olotables");
        }
        self.work("Choosing a file…", cx, move |_| {
            let folder = folder.or_else(olo_xdg::home_dir).unwrap_or_else(|| PathBuf::from("/"));
            let panel = match task {
                Picker::Save(_) => FilePanel::save(folder, name).message("Use .olotables to keep every sheet and format. A plain sheet can also be saved as .csv."),
                Picker::Export(_) => FilePanel::save(folder, name),
                Picker::Open => {
                    let sheets = file_panel::Filter::new("Spreadsheets").glob("*.csv").glob("*.tsv").glob("*.olotables").glob("*.xlsx").glob("*.ods");
                    FilePanel::open(folder).filters(vec![sheets, file_panel::Filter::new("All Files").glob("*")], 0)
                }
                Picker::Import => {
                    FilePanel::open(folder).filters(vec![file_panel::Filter::new("Delimited Text").glob("*.csv").glob("*.tsv").glob("*.txt"), file_panel::Filter::new("All Files").glob("*")], 0)
                }
            };
            Ok(Done::Panel(Box::new(panel), task))
        });
    }

    fn export(&mut self, kind: Export, path: PathBuf, expected: Option<Identity>, cx: &mut Cx<Self>) {
        if storage::extension(&path) != kind.extension() {
            self.problem(&olo_kit::tr!("Use a .{} file name for this export.", kind.extension()), cx);
            return;
        }
        if self.file.as_ref().is_some_and(|(original, _)| original == &path) {
            self.problem("Choose a different file to keep the original workbook.", cx);
            return;
        }
        let book = self.document.book.clone();
        self.work("Exporting…", cx, move |progress| {
            let stop = progress.stop.clone();
            let mut tick = |n| progress.tick(n);
            let (data, notes) = match kind {
                Export::Xlsx | Export::Ods => office::export(&book, matches!(kind, Export::Ods), &mut tick)?,
                Export::Csv => {
                    let notes = if book.simple_csv() {
                        Vec::new()
                    } else {
                        vec![olo_kit::words::tr("CSV keeps the active sheet’s entries only. It omits formatting, charts, rules and other sheets.").into()]
                    };
                    (book.sheet().csv().into_bytes(), notes)
                }
                Export::Pdf(choice) => (printing::pdf(&book, choice.as_ref(), &stop, &mut tick)?, Vec::new()),
            };
            Ok(Done::Output(Output { path, expected, data }, notes))
        });
    }

    fn put_output(&mut self, output: Output, cx: &mut Cx<Self>) {
        self.work("Saving…", cx, move |progress| {
            storage::write(&output.path, output.expected, &output.data, &mut |n| progress.tick(n))?;
            Ok(Done::Exported)
        });
        if let Some(job) = &mut self.job {
            job.saving = true;
        }
    }

    pub(super) fn print(&mut self, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        self.dialog = true;
        self.lock_fields(cx);
        let send = cx.messenger();
        olo_print::panel::kit::show(olo_print::panel::kit::window_options("Print"), None, move |choice| {
            send.send(Message(Event::Print(choice)));
        });
    }

    fn print_choice(&mut self, choice: olo_print::panel::Choice, cx: &mut Cx<Self>) {
        let Some(printer) = choice.printer.clone() else {
            return self.panel(Picker::Export(Export::Pdf(Some(choice))), cx);
        };
        let book = self.document.book.clone();
        self.work("Printing…", cx, move |progress| {
            let stop = progress.stop.clone();
            let bytes = printing::pdf(&book, Some(&choice), &stop, &mut |n| progress.tick(n))?;
            progress.tick(bytes.len())?;
            let job = olo_print::ipp::Job { name: book.sheet().name.clone(), copies: choice.copies, media: Some(choice.paper.pwg.into()), pages: None, two_sided: false };
            olo_print::ipp::print(&printer, &bytes, &job)?;
            Ok(Done::Exported)
        });
        if let Some(job) = &mut self.job {
            job.saving = true;
        }
    }

    pub(super) fn preview_text(&mut self, source: import::Source, cx: &mut Cx<Self>) {
        self.work("Reading text…", cx, move |progress| Ok(Done::Preview(source.preview(&mut |n| progress.tick(n)))));
    }

    pub(super) fn import_text(&mut self, cx: &mut Cx<Self>) {
        let Some(source) = self.importing.clone() else { return };
        self.edit_book("Import Text", cx, move |book, _, progress| {
            let sheet = source.read(&mut |n| progress.tick(n))?;
            let name = book.next_name("Sheet");
            book.add(sheet, &name)?;
            Ok(Selection::default())
        });
    }

    pub(super) fn save(&mut self, save_as: bool, next: Intent, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            self.abandon_close(cx);
            return;
        }
        if !save_as
            && let Some((path, id)) = self.file.clone()
            && (storage::extension(&path) == "olotables" || storage::extension(&path) == "csv" && self.document.book.simple_csv())
        {
            self.write(path, Some(id), next, cx);
        } else {
            self.panel(Picker::Save(next), cx);
        }
    }

    fn write(&mut self, path: PathBuf, expected: Option<Identity>, next: Intent, cx: &mut Cx<Self>) {
        let sheet = self.document.book.clone();
        self.work("Saving…", cx, move |progress| {
            let id = storage::save(&path, expected, &sheet, &mut |n| progress.tick(n))?;
            Ok(Done::Saved(path, id, next))
        });
        if let Some(job) = &mut self.job {
            job.saving = true;
        }
    }

    fn replace(&mut self, sheet: Workbook, file: Option<(PathBuf, Identity)>, cx: &mut Cx<Self>) {
        self.importing = None;
        self.inspector.chart = 0;
        self.document = Document::from_book(sheet, false);
        self.file = file;
        self.set_selection(Selection::default(), cx);
        self.recalculate(cx);
        if self.shown {
            self.focus_document(cx);
        }
    }

    fn restored(&mut self, document: Document, cx: &mut Cx<Self>) {
        let Some(state) = self.restoring.take() else { return };
        self.document = document;
        self.file = serde_json::from_value::<(Vec<u8>, Identity)>(state["file"].clone()).ok().map(|(bytes, stamp)| (PathBuf::from(OsString::from_vec(bytes)), stamp));
        let selection = serde_json::from_value::<Selection>(state["selection"].clone()).ok().filter(|s| s.cursor.valid() && s.anchor.valid()).unwrap_or_default();
        self.set_selection(selection, cx);
        self.resume_inspector_draft(&state["inspector_draft"], cx);
        if let Ok([x, y]) = serde_json::from_value::<[f32; 2]>(state["scroll"].clone()) {
            self.scroll.set_offset_once_laid_out(cx, point(px(x), px(y)));
        }
        if let Some(text) = state["editor"].as_str() {
            self.editor.update(cx, |field, cx| field.set_text(text, cx));
        }
        if self.shown {
            self.editor.update(cx, |f, cx| f.set_enabled(true, cx));
            self.focus_document(cx);
        }
        self.recalculate(cx);
    }

    pub(super) fn copy(&mut self, cut: bool, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let mut book = self.document.book.clone();
        let selection = self.selection;
        self.work(if cut { "Cutting…" } else { "Copying…" }, cx, move |progress| {
            let values = progress.values(&book, Some(selection));
            let item = clip::copy(book.sheet_mut(), &values, selection, cut, &mut |n| progress.tick(n))?;
            if cut {
                book.measure()?;
            }
            Ok(Done::Copied(item, cut.then_some((book, selection))))
        });
    }

    pub(super) fn paste(&mut self, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let (job, progress) = self.job("Pasting…", cx);
        self.job = Some(job);
        self.lock_fields(cx);
        clipboard::paste_bounded_first(
            |offered| {
                clip::ORDER
                    .into_iter()
                    .filter(|mime| offered.iter().any(|m| m == mime))
                    .map(|mime| (mime, if mime == clip::MIME { crate::workbook::MAX_BOOK } else { crate::sheet::MAX_BYTES }))
                    .collect()
            },
            |mime, data| data.ok().map(|bytes| (mime, bytes)),
            move |item| {
                progress.send.send(Message(Event::Paste(progress.id, item)));
            },
        );
    }

    pub(super) fn fill(&mut self, mode: Fill, cx: &mut Cx<Self>) {
        let label = match mode {
            Fill::Down => "Fill Down",
            Fill::Right => "Fill Right",
            Fill::Series(_) => "Fill Series",
        };
        self.edit_book(label, cx, move |book, selection, progress| {
            let values = progress.values(book, None);
            data::fill(book.sheet_mut(), &values, selection, mode, &mut |n| progress.tick(n))
        });
    }

    pub(super) fn clear(&mut self, cx: &mut Cx<Self>) {
        self.edit_book("Clear", cx, move |book, selection, progress| {
            let values = progress.values(book, None);
            clip::clear(book.sheet_mut(), &values, selection, &mut |n| progress.tick(n))?;
            Ok(selection)
        });
    }

    fn finished(&mut self, done: Done, cx: &mut Cx<Self>) {
        match done {
            Done::Opened(path, sheet, id, notes) => {
                self.replace(sheet, Some((path, id)), cx);
                if !notes.is_empty() {
                    open_alert(cx, "Tables", "warning", &notes.join("\n"), &["OK"], |_, _| {});
                }
            }
            Done::Saved(path, id, next) => {
                self.file = Some((path, id));
                self.document.saved();
                self.then(next, cx);
            }
            Done::Restored(sheet) => self.restored(sheet, cx),
            Done::Edited(book, next, label) => {
                if label == "Import Text" {
                    self.importing = None;
                }
                self.document.record(book, self.selection, label, None);
                self.set_selection(next, cx);
                self.recalculate(cx);
            }
            Done::Found(at) => self.set_selection(Selection::single(at), cx),
            Done::Preview(source) => self.importing = Some(source),
            Done::Exported => {}
            Done::Output(output, notes) => {
                if notes.is_empty() {
                    self.put_output(output, cx);
                } else {
                    let send = cx.messenger();
                    let pending = std::cell::RefCell::new(Some(output));
                    self.dialog = open_alert(cx, "Export", "warning", &notes.join("\n"), &["Cancel", "Export"], move |choice, _| {
                        let reply = if *choice == Some(1) { pending.take() } else { None };
                        send.send(Message(Event::Export(reply)));
                    })
                    .is_some();
                }
            }
            Done::Panel(panel, task) => {
                let send = cx.messenger();
                let title = match task {
                    Picker::Save(_) => "Save As",
                    Picker::Open => "Open",
                    Picker::Export(_) => "Export",
                    Picker::Import => "Import Text",
                };
                self.dialog = file_panel::show_here(cx, title, *panel, move |answer| {
                    send.send(Message(Event::Panel(task.clone(), answer.result, answer.replacing)));
                })
                .is_some();
                if !self.dialog {
                    self.abandon_close(cx);
                }
            }
            Done::Copied(item, None) => clipboard::write(item),
            Done::Copied(item, Some((book, selection))) => {
                // The source stays intact until the clipboard owns every
                // representation. Publish all disjoint rows as one edit.
                let (job, progress) = self.job("Cutting…", cx);
                self.job = Some(job);
                clipboard::write_then(item, move |accepted| {
                    let result = if accepted { Ok(Done::Edited(book, selection, "Cut")) } else { Err("The clipboard couldn’t accept the selection. No cells were cleared.".into()) };
                    progress.send.send(Message(Event::Finished(progress.id, result)));
                });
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
            Event::Panel(task, answer, expected) => {
                self.dialog = false;
                if let PanelResult::Chosen(path) = answer {
                    match task {
                        Picker::Open => self.open(path, cx),
                        Picker::Save(next) => self.write(path, expected, next, cx),
                        Picker::Export(kind) => self.export(kind, path, expected, cx),
                        Picker::Import => self.work("Reading text…", cx, move |progress| {
                            let (bytes, _) = storage::read(&path, &mut |n| progress.tick(n))?;
                            Ok(Done::Preview(import::Source::new(bytes).preview(&mut |n| progress.tick(n))))
                        }),
                    }
                } else {
                    self.abandon_close(cx);
                }
            }
            Event::Export(output) => {
                self.dialog = false;
                if let Some(output) = output {
                    self.put_output(output, cx);
                }
            }
            Event::Print(choice) => {
                self.dialog = false;
                if let Some(choice) = choice {
                    self.print_choice(choice, cx);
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
            Event::Results(id, results, geometry, plot) => {
                if self.calculating.as_ref().is_some_and(|job| job.id == id) {
                    self.calculating = None;
                    self.results = Arc::new(results);
                    self.plot = plot;
                    if let Some(grid) = geometry {
                        self.geometry = grid;
                    }
                    self.generation += 1;
                    cx.invalidate();
                }
                return;
            }
            event => {
                let Some(current) = &self.job else { return };
                let id = match &event {
                    Event::Paste(id, _) | Event::Finished(id, _) => *id,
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
                    Event::Finished(_, Err(reason)) => {
                        self.restoring = None;
                        self.problem(&reason, cx);
                    }
                    Event::Paste(_, None) => self.problem("The clipboard has no text or table that fits this sheet.", cx),
                    Event::Paste(_, Some((mime, bytes))) => {
                        self.edit_book("Paste", cx, move |book, range, progress| {
                            let values = progress.values(book, None);
                            clip::paste(book.sheet_mut(), &values, range.corners().0, mime, &bytes, &mut |n| progress.tick(n))
                        });
                    }
                    _ => {}
                }
            }
        }
        self.lock_fields(cx);
        if !self.locked() {
            if self.shown && !self.editor.is_focused(cx) && !self.location.is_focused(cx) {
                self.focus_document(cx);
            }
            if self.closing && !self.approved {
                cx.request_close();
            }
        }
    }
}
