//! Native comparison and merge documents. OTalk changes presentation.
//! File selections, working text, reviews and write permissions stay here.

mod actions;
mod composition;
mod controls;
mod editor;
mod engine;
mod files;
mod git;
mod images;
mod inspector;
mod merge;
mod patch;
mod results;
mod session;
#[cfg(test)]
mod tests;
mod write;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Cx, Element, FocusHandle, LocalWindow, Pixels, ScrollHandle, Size, View, WindowCx,
    file_panel::{self, FilePanel, PanelResult, PanelView},
    tr,
    widgets::{ListModel, alert::open_protected_alert_over},
};

use actions::Purpose;
use editor::Editing;
use engine::{Entry, Report, Status};
use files::{Filters, Lines};
use images::Preview;
use inspector::{Inspector, Section};
pub use merge::changed_lines;

/// Combine independent and identical line changes on a worker. A conflict
/// returns None so the caller can ask for a choice without inserting
/// markers into the document. Line endings stay as supplied.
pub fn merge_text(base: &str, local: &str, incoming: &str, stop: &AtomicBool) -> Result<Option<String>, String> {
    let (text, merge) = merge::three_way(base, [local, incoming], stop)?;
    Ok(merge.conflicts.is_empty().then_some(text))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Files,
    Folders,
    Images,
}

impl Mode {
    fn parse(name: &str) -> Self {
        match name {
            "folders" => Self::Folders,
            "images" | "overlay" | "reveal" | "blink" | "difference" => Self::Images,
            _ => Self::Files,
        }
    }
}

struct FolderVisit {
    paths: [PathBuf; 2],
    selected: Option<PathBuf>,
}

pub struct Workspace {
    mode: Mode,
    paths: [PathBuf; 2],
    folders: Option<FolderVisit>,
    report: Option<Report>,
    list: ListModel,
    changes_only: bool,
    filters: Filters,
    editing: Editing,
    merge_requested: bool,
    inspector: Inspector,
    distraction_free: bool,
    revision: u64,
    image: images::Options,
    preview: Option<Preview>,
    sizing: bool,
    composition: Option<Arc<olo_kit::parts::Part>>,
    surface: Size<Pixels>,
    canvas: Size<Pixels>,
    image_bounds: [std::cell::Cell<olo_kit::Bounds<Pixels>>; 2],
    wells: [ScrollHandle; 2],
    focus: FocusHandle,
    room: Size<Pixels>,
    task: u64,
    stop: Arc<AtomicBool>,
    progress: Option<String>,
    problem: Option<String>,
    notice: Option<String>,
    panel: Option<LocalWindow<PanelView>>,
    review: Option<Arc<write::Plan>>,
    review_list: ListModel,
    writing: bool,
    confirming: bool,
    approved_close: bool,
    watcher: Option<olo_kit::watch::Watch>,
    watch_generation: u64,
    refresh_pending: bool,
    auto_refresh: bool,
    stale: bool,
    visible: bool,
    blink_timer: Option<olo_kit::TimerId>,
}

pub struct Update(u64, Event);
type Apply = Box<dyn FnOnce(&mut Workspace, &mut Cx<Workspace>) + Send>;

enum Event {
    Panel(Purpose, Box<FilePanel>),
    Picked(Purpose, PanelResult),
    Progress(String, Vec<Entry>),
    Preview(Option<Preview>),
    Analyzed(u64, Result<Lines, String>),
    Apply(Apply),
    Approval(bool),
    Discard(bool, bool),
    External,
    Watching(Option<olo_kit::watch::Watch>, bool),
}

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        Self {
            mode: Mode::Files,
            paths: Default::default(),
            folders: None,
            report: None,
            list: ListModel::new(false),
            changes_only: false,
            filters: Filters::default(),
            editing: Editing::default(),
            merge_requested: false,
            inspector: Inspector::new(cx),
            distraction_free: false,
            revision: 0,
            image: Default::default(),
            preview: None,
            sizing: false,
            canvas: Size::default(),
            composition: None,
            surface: Size::default(),
            image_bounds: Default::default(),
            wells: [ScrollHandle::new(), ScrollHandle::new()],
            focus: FocusHandle::new(),
            room: Size::default(),
            task: 0,
            stop: Arc::new(AtomicBool::new(false)),
            progress: None,
            problem: None,
            notice: None,
            panel: None,
            review: None,
            review_list: ListModel::new(false),
            writing: false,
            confirming: false,
            approved_close: false,
            watcher: None,
            watch_generation: 0,
            refresh_pending: false,
            auto_refresh: true,
            stale: false,
            visible: true,
            blink_timer: None,
        }
    }

    /// Tracker passes left, right, and optionally a common ancestor.
    pub fn open_files(&mut self, paths: Vec<PathBuf>, cx: &mut Cx<Self>) {
        if self.session_blocked(cx) {
            return;
        }
        if !(1..=3).contains(&paths.len()) || paths.iter().any(|path| !path.is_absolute()) {
            self.problem = Some(tr!("Choose one or two files, two folders or a pair and their common ancestor.").into());
            cx.invalidate();
            return;
        }
        if paths.len() == 1 && paths[0].extension().is_some_and(|e| e.eq_ignore_ascii_case("olocompare")) {
            self.read_session(paths[0].clone(), cx);
            return;
        }
        self.reset(cx);
        self.folders = None;
        let pair = [paths[0].clone(), paths.get(1).cloned().unwrap_or_default()];
        let base = paths.get(2).cloned();
        self.background(
            tr!("Opening…"),
            move |_, _| engine::mode_for(&pair).map(|mode| (mode, pair, base)),
            |v, (mode, pair, base), cx| {
                v.mode = mode;
                v.paths = pair;
                v.merge_requested = base.is_some() && mode == Mode::Files;
                if v.merge_requested {
                    v.editing.ancestor = base;
                }
                v.start(None, cx);
                v.publish_mode(cx);
            },
            cx,
        );
    }

    fn display_mode(&self) -> &'static str {
        match self.mode {
            Mode::Images => self.image.kind.name(),
            Mode::Folders => "folders",
            Mode::Files if self.editing.merging() || self.merge_requested => "merge",
            Mode::Files if self.editing.visible => "edit",
            Mode::Files if self.editing.unified => "unified",
            _ => "files",
        }
    }

    // The original ComparisonView accepts only these three names. Sending
    // it a subview such as “difference” would switch it back to Files and
    // discard the image pair. DocumentModel has the full set of choices.
    fn script_mode(&self) -> &'static str {
        if self.composition.is_some() {
            return self.display_mode();
        }
        match self.mode {
            Mode::Files => "files",
            Mode::Folders => "folders",
            Mode::Images => "images",
        }
    }

    fn publish_mode(&self, cx: &mut Cx<Self>) {
        cx.emit(self.script_mode().to_owned());
    }

    /// Selecting a view is side-effect free. Only a native command can
    /// choose an input, start a merge or accept a write.
    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        if mode != self.script_mode() {
            self.select_view(mode, cx);
        }
    }

    fn select_view(&mut self, mode: &str, cx: &mut Cx<Self>) {
        if mode == self.display_mode() {
            return;
        }
        let next = Mode::parse(mode);
        if !self.idle() || self.composing(cx) || (next != self.mode && self.editing.dirty()) || (self.editing.merging() && self.editing.dirty()) {
            self.notice = Some(tr!("Save or discard your edits before switching comparisons.").into());
            self.publish_mode(cx);
            cx.invalidate();
            return;
        }
        if next != self.mode {
            self.reset(cx);
            self.paths = Default::default();
            self.mode = next;
            if next == Mode::Folders
                && let Some(visit) = &self.folders
            {
                // The directory watches stopped while inspecting a pair.
                self.paths = visit.paths.clone();
                self.start(None, cx);
                return;
            }
        }
        if self.editing.merging() && mode != "merge" {
            if let Some(draft) = &mut self.editing.draft {
                draft.merge = None;
            }
            self.editing.active = 1;
            self.editing.history = Default::default();
        }
        let previous_row = self.current_row();
        self.merge_requested = mode == "merge";
        self.editing.visible = mode == "edit" || (self.merge_requested && self.editing.merging());
        self.editing.unified = mode == "unified";
        if self.mode == Mode::Files && self.editing.draft.is_some() && !self.editing.merging() {
            self.go(previous_row, cx);
            if self.editing.visible {
                self.editing.editors[self.editing.active].focus(cx);
            }
        }
        if self.mode == Mode::Images {
            self.image.kind = images::Display::parse(mode);
        }
        self.blink(cx);
        cx.invalidate();
    }

    fn ready(&self) -> bool {
        self.paths.iter().all(|p| !p.as_os_str().is_empty())
    }
    fn idle(&self) -> bool {
        self.panel.is_none() && self.progress.is_none() && !self.confirming && !self.writing && self.review.is_none()
    }
    fn composing(&self, cx: &WindowCx) -> bool {
        self.editing.editors.iter().any(|e| e.is_composing() || e.is_dragging()) || self.inspector.composing(cx)
    }
    fn clean(&self, cx: &WindowCx) -> bool {
        self.idle() && !self.editing.dirty() && !self.composing(cx)
    }
    fn lines(&self) -> Option<&Lines> {
        if let Some(Report::Files(lines)) = &self.report { Some(lines) } else { None }
    }
    fn aligned(&self) -> bool {
        self.editing.pending.is_none()
            && self.lines().and_then(|l| l.source.as_ref()).zip(self.editing.draft.as_ref()).is_some_and(|(p, d)| Arc::ptr_eq(&p[0], &d.text[0]) && Arc::ptr_eq(&p[1], &d.text[1]))
    }

    fn cancel(&mut self, cx: &mut Cx<Self>) {
        self.stop.store(true, Ordering::Relaxed);
        self.task += 1;
        self.stop = Arc::new(AtomicBool::new(false));
        self.progress = None;
        self.sizing = false;
        if let Some(stop) = self.editing.pending.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(panel) = self.panel.take() {
            panel.close(cx);
        }
    }

    fn reset(&mut self, cx: &mut Cx<Self>) {
        self.cancel(cx);
        self.unwatch();
        let mut clean = Editing::default();
        // A Git refresh can replace the draft without moving either
        // editor. The canvas reports its bounds only when they change.
        // Keep those controls and clear their text, selections and undo.
        if self.editing.visible && self.editing.draft.is_some() {
            std::mem::swap(&mut clean.editors, &mut self.editing.editors);
            for editor in &mut clean.editors {
                editor.reset("");
            }
        }
        self.editing = clean;
        self.merge_requested = false;
        self.list = ListModel::new(false);
        self.problem = None;
        self.notice = None;
        self.report = None;
        self.preview = None;
        self.review = None;
        self.stale = false;
        self.image.reset();
        self.blink(cx);
        self.revision = self.revision.wrapping_add(1);
    }

    fn background<T: Send + 'static>(
        &mut self,
        status: &str,
        work: impl FnOnce(&AtomicBool, &mut dyn FnMut(String)) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Cx<Self>) + Send + 'static,
        cx: &mut Cx<Self>,
    ) {
        self.cancel(cx);
        self.notice = None;
        self.problem = None;
        self.progress = Some(status.to_owned());
        self.focus.focus(cx);
        let resume_diff = self.editing.draft.is_some() && !self.aligned();
        let (task, stop, notify) = (self.task, self.stop.clone(), cx.messenger());
        cx.work(
            move || {
                let mut last = std::time::Instant::now();
                work(&stop, &mut |status| {
                    if last.elapsed() >= std::time::Duration::from_millis(110) {
                        notify.send(Update(task, Event::Progress(status, vec![])));
                        last = std::time::Instant::now();
                    }
                })
            },
            move |result| {
                Update(
                    task,
                    Event::Apply(Box::new(move |v, cx| {
                        v.progress = None;
                        v.writing = false;
                        match result {
                            Ok(value) => done(v, value, cx),
                            Err(why) => {
                                if v.report.is_some() || v.editing.draft.is_some() {
                                    v.notice = Some(why);
                                } else {
                                    v.problem = Some(why);
                                }
                            }
                        }
                        if resume_diff && v.task == task && v.idle() && !v.aligned() && v.editing.pending.is_none() {
                            v.rediff(cx);
                        }
                    })),
                )
            },
        );
        cx.invalidate();
    }

    fn start(&mut self, selection: Option<usize>, cx: &mut Cx<Self>) {
        self.read(selection, None, cx);
    }

    fn reset_for_refresh(&mut self, cx: &mut Cx<Self>) {
        let visible = self.editing.visible;
        let unified = self.editing.unified;
        let folded = self.editing.folded;
        let numbers = self.editing.show_numbers;
        let linked = self.editing.linked;
        let ancestor = self.editing.ancestor.take();
        let merge = self.merge_requested;
        self.reset(cx);
        self.editing.visible = visible;
        self.editing.unified = unified;
        self.editing.folded = folded;
        self.editing.linked = linked;
        self.editing.show_numbers = numbers;
        self.merge_requested = merge;
        self.editing.ancestor = ancestor;
    }

    fn read(&mut self, selection: Option<usize>, page: Option<u64>, cx: &mut Cx<Self>) {
        if self.editing.dirty() || self.writing {
            return;
        }
        let entry = if self.mode == Mode::Folders { self.folders.take().and_then(|v| v.selected).or_else(|| selection.and_then(|_| self.selected()).map(|r| r.path.clone())) } else { None };
        // An edit on the other side may still be redoable after an
        // automatic refresh. Never replay it against a different file.
        let history =
            if self.stale && self.editing.history.count() > 0 && !self.editing.merging() { self.editing.draft.as_ref().map(|d| (d.versions, std::mem::take(&mut self.editing.history))) } else { None };
        self.reset_for_refresh(cx);
        if self.ready() {
            self.progress = Some(
                match self.mode {
                    Mode::Files => tr!("Comparing files…"),
                    Mode::Folders => tr!("Comparing folders…"),
                    Mode::Images => tr!("Comparing images…"),
                }
                .into(),
            );
            self.focus.focus(cx);
            let (task, mode, paths, filters) = (self.task, self.mode, self.paths.clone(), self.filters.clone());
            let notify = cx.messenger();
            let stop = self.stop.clone();
            cx.work(
                move || {
                    let report = engine::run(mode, &paths, &filters, page, &stop, |status, rows| {
                        notify.send(Update(task, Event::Progress(status, rows)));
                    });
                    let selected = match (&report, entry) {
                        (Ok(Report::Folders(rows)), Some(name)) => rows.iter().position(|r| r.path == name).or(selection),
                        _ => selection,
                    };
                    (report, selected)
                },
                move |(result, selection)| {
                    Update(
                        task,
                        Event::Apply(Box::new(move |v, cx| {
                            v.finish(result, selection, cx);
                            if let Some((versions, history)) = history
                                && let Some(d) = &v.editing.draft
                                && history.applies_to(&versions, d)
                            {
                                v.editing.history = history;
                            }
                        })),
                    )
                },
            );
        }
        cx.invalidate();
    }

    fn selected(&self) -> Option<&Entry> {
        let Some(Report::Folders(rows)) = &self.report else { return None };
        rows.get(self.list.selected_row()?)
    }

    fn inspect(&mut self, mode: Option<Mode>, cx: &mut Cx<Self>) {
        let Some(row) = self.selected().filter(|r| r.can_open()) else { return };
        let mode = mode.unwrap_or_else(|| if image::ImageFormat::from_path(&row.path).is_ok() { Mode::Images } else { Mode::Files });
        let selected = row.path.clone();
        let paths = self.paths.each_ref().map(|dir| dir.join(&selected));
        self.folders = Some(FolderVisit { paths: std::mem::replace(&mut self.paths, paths), selected: Some(selected) });
        self.mode = mode;
        self.image.kind = images::Display::Pair;
        self.start(None, cx);
        self.publish_mode(cx);
    }

    fn current_row(&self) -> usize {
        let row = self.list.selected_row().unwrap_or(0);
        if self.editing.visible {
            return row;
        }
        if let Some(lines) = self.lines() {
            if self.editing.unified {
                return lines.unified.get(row).map(|v| v.0).unwrap_or(row);
            }
            if self.editing.folded {
                return lines.compact.get(row).copied().unwrap_or(row);
            }
        }
        row
    }

    fn go(&mut self, row: usize, cx: &mut Cx<Self>) {
        let Some(Report::Files(lines)) = &self.report else { return };
        let shown = if self.editing.visible {
            for side in 0..2 {
                let at = lines.offset_at(side, row);
                self.editing.select(side, at..at);
            }
            row
        } else if self.editing.unified {
            lines.unified_at.get(row).copied().unwrap_or(row)
        } else if self.editing.folded {
            lines.compact.partition_point(|&i| i < row)
        } else {
            row
        };
        self.list.select_row(shown);
        self.list.reveal(cx, shown);
        if !self.editing.visible {
            self.list.focus(cx);
        }
        cx.invalidate();
    }

    fn step(&mut self, forward: bool, cx: &mut Cx<Self>) {
        if self.editing.merging() {
            if let Some(merge) = self.editing.draft.as_mut().and_then(|d| d.merge.as_mut()) {
                Arc::make_mut(merge).next(forward);
            }
            self.editing.follow_conflict();
            cx.invalidate();
            return;
        }
        let Some(lines) = self.lines() else { return };
        if lines.hunks.is_empty() {
            return;
        }
        let at = self.current_row();
        let i = if forward { lines.hunks.partition_point(|n| *n <= at) % lines.hunks.len() } else { (lines.hunks.partition_point(|n| *n < at) + lines.hunks.len() - 1) % lines.hunks.len() };
        self.go(lines.hunks[i], cx);
    }

    fn finish(&mut self, result: Result<Report, String>, selection: Option<usize>, cx: &mut Cx<Self>) {
        self.progress = None;
        self.list = ListModel::new(false);
        match result {
            Ok(report) => {
                let (len, current) = match &report {
                    Report::Files(lines) => {
                        self.editing.from_report(lines);
                        (lines.rows.len(), lines.hunks.first().copied())
                    }
                    Report::Folders(rows) => (if self.changes_only { rows.partition_point(|r| r.status != Status::Same) } else { rows.len() }, Some(0)),
                    Report::Images(_) => (0, None),
                };
                self.report = Some(report);
                if let Some(row) = selection.filter(|row| *row < len).or(current).filter(|row| *row < len) {
                    if self.mode == Mode::Files {
                        self.go(row, cx);
                    } else {
                        self.list.select_row(row);
                        self.list.reveal(cx, row);
                    }
                }
                self.watch(cx);
                self.blink(cx);
                if self.merge_requested
                    && self.editing.draft.is_some()
                    && let Some(path) = self.editing.ancestor.clone()
                {
                    self.begin_merge(Some(path), cx);
                }
            }
            Err(why) => {
                self.report = None;
                self.problem = Some(why);
            }
        }
    }

    fn discard(&mut self, close: bool, cx: &mut Cx<Self>) {
        if self.confirming || self.writing {
            return;
        }
        let owner = cx.messenger();
        let task = self.task;
        self.confirming = true;
        open_protected_alert_over(
            cx.window_id(),
            tr!("Discard changes?"),
            "warning",
            tr!("All unsaved edits and conflict choices in this comparison will be lost."),
            &["Discard", "Cancel"],
            move |answer| {
                owner.send(Update(task, Event::Discard(answer == Some(0), close)));
            },
        );
        cx.invalidate();
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl View for Workspace {
    type Message = Update;
    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        self.perform(command, cx)
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if std::mem::take(&mut self.approved_close) {
            return true;
        }
        if self.writing || self.confirming || self.composing(cx) {
            return false;
        }
        if self.editing.dirty() {
            cx.defer_close();
            self.discard(true, cx);
            false
        } else {
            true
        }
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.visible = false;
        self.cancel(cx);
        self.blink(cx);
        self.unwatch();
    }
    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        self.visible = shown;
        self.blink(cx);
    }

    fn message(&mut self, Update(task, event): Update, cx: &mut Cx<Self>) {
        if matches!(event, Event::External) {
            if self.watch_generation == task {
                self.changed_on_disk(cx);
            }
            return;
        }
        if let Event::Watching(watch, changed) = event {
            if self.watch_generation == task {
                self.watcher = watch;
                if changed {
                    self.stale = true;
                    self.warn_disk_change();
                    cx.invalidate();
                }
            }
            return;
        }
        if self.task != task {
            return;
        }
        match event {
            Event::Panel(purpose, panel) => {
                self.progress = None;
                let owner = cx.messenger();
                self.panel = file_panel::show_here(cx, purpose.title(), *panel, move |answer| {
                    owner.send(Update(task, Event::Picked(purpose, answer.result)));
                });
                if self.panel.is_none() {
                    self.notice = Some(tr!("Couldn’t open the file panel.").into());
                }
            }
            Event::Picked(purpose, result) => {
                self.panel = None;
                if let PanelResult::Chosen(path) = result {
                    self.picked(purpose, path, cx);
                } else if !self.aligned() && self.editing.draft.is_some() {
                    self.rediff(cx);
                }
            }
            Event::Progress(status, batch) => {
                self.progress = Some(status);
                if !batch.is_empty()
                    && let Report::Folders(rows) = self.report.get_or_insert_with(|| Report::Folders(Arc::default()))
                {
                    Arc::make_mut(rows).extend(batch);
                }
            }
            Event::Preview(preview) => {
                self.sizing = false;
                if preview.is_none() {
                    self.problem = Some(tr!("Couldn’t make a preview of these images.").into());
                    self.report = None;
                }
                self.preview = preview;
            }
            Event::Analyzed(id, result) => self.accept_analysis(id, result, cx),
            Event::Apply(apply) => apply(self, cx),
            Event::Approval(approved) => {
                self.confirming = false;
                if approved {
                    self.commit(cx);
                }
            }
            Event::Discard(approved, close) => {
                self.confirming = false;
                if approved && close {
                    self.approved_close = true;
                    cx.close_window();
                } else if approved {
                    let revisions = self.git_revisions();
                    self.reset(cx);
                    if let Some(refs) = revisions {
                        self.compare_git(self.paths.clone(), refs, None, cx);
                    } else if self.ready() {
                        self.start(None, cx);
                    }
                } else if close {
                    cx.cancel_deferred_close();
                }
            }
            Event::External | Event::Watching(..) => {}
        }
        cx.invalidate();
    }
    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.fit(cx);
        self.controls(cx)
    }
}
