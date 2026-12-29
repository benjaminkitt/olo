//! A read-only comparison view. The host chooses a mode. The native
//! window owns the file panels, the selected paths and the results.

mod controls;
mod engine;
mod files;
mod images;
mod results;
#[cfg(test)]
mod tests;

use std::{
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Cx, Element, FocusHandle, LocalWindow, Menu, Pixels, ScrollHandle, Size, View, WindowCx,
    file_panel::{self, FilePanel, PanelResult, PanelView},
    tr,
    widgets::ListModel,
};
use serde_json::{Value, json};

use engine::{Entry, Report, Status};
use images::{Preview, Request};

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
            "images" => Self::Images,
            _ => Self::Files,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Folders => "folders",
            Self::Images => "images",
        }
    }
}

struct FolderVisit {
    paths: [PathBuf; 2],
    entries: Option<Vec<Entry>>,
    list: ListModel,
}

pub struct Workspace {
    mode: Mode,
    paths: [PathBuf; 2],
    folders: Option<FolderVisit>,
    report: Option<Report>,
    list: ListModel,
    changes_only: bool,
    difference: bool,
    preview: Option<Preview>,
    sizing: bool,
    canvas: Size<Pixels>,
    wells: [ScrollHandle; 2],
    focus: FocusHandle,
    room: Size<Pixels>,
    task: u64,
    stop: Arc<AtomicBool>,
    progress: Option<String>,
    problem: Option<String>,
    panel: Option<LocalWindow<PanelView>>,
}

/// Worker replies carry the comparison that requested them. A late panel
/// answer or finished preview cannot replace a newer selection.
pub struct Update(u64, Event);

enum Event {
    Open([PathBuf; 2], Result<Mode, String>),
    Panel(usize, Box<FilePanel>),
    Picked(usize, PanelResult),
    Progress(String, Vec<Entry>),
    Finished(Result<Report, String>, Option<usize>),
    Preview(Option<Preview>),
}

impl Workspace {
    pub fn new(_: &mut Cx<Self>) -> Self {
        Self {
            mode: Mode::Files,
            paths: Default::default(),
            folders: None,
            report: None,
            list: ListModel::new(false),
            changes_only: false,
            difference: false,
            preview: None,
            sizing: false,
            canvas: Size::default(),
            wells: [ScrollHandle::new(), ScrollHandle::new()],
            focus: FocusHandle::new(),
            room: Size::default(),
            task: 0,
            stop: Arc::new(AtomicBool::new(false)),
            progress: None,
            problem: None,
            panel: None,
        }
    }

    /// Tracker hands the native host one pair per window.
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        self.reset(cx);
        self.folders = None;
        self.paths = Default::default();
        if !(1..=2).contains(&files.len()) || files.iter().any(|path| !path.is_absolute()) {
            self.problem = Some(tr!("Choose one or two files or folders.").into());
        } else {
            let task = self.task;
            let mut paths = [PathBuf::new(), PathBuf::new()];
            for (side, path) in files.into_iter().enumerate() {
                paths[side] = path;
            }
            self.progress = Some(tr!("Opening…").into());
            cx.work(
                move || {
                    let mode = engine::mode_for(&paths);
                    (paths, mode)
                },
                move |(paths, mode)| Update(task, Event::Open(paths, mode)),
            );
        }
        cx.invalidate();
    }

    /// A mode change from OTalk never starts a file operation.
    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let next = Mode::parse(mode);
        if self.mode == next {
            return;
        }
        self.reset(cx);
        self.paths = Default::default();
        self.mode = next;
        self.difference = false;
        if next == Mode::Folders
            && let Some(visit) = self.folders.take()
        {
            self.paths = visit.paths;
            self.list = visit.list;
            self.report = visit.entries.map(Report::Folders);
        }
        cx.invalidate();
    }

    /// Private window handoff. OTalk only receives `Mode::name`.
    pub fn snapshot(&self, _: &WindowCx) -> Value {
        let paths = |paths: &[PathBuf; 2]| paths.each_ref().map(|p| p.to_str().map_or_else(|| olo_kit::files::file_uri(p), str::to_owned));
        let saved = json!({
            "mode": self.mode.name(), "paths": paths(&self.paths),
            "folders": self.folders.as_ref().map(|visit| paths(&visit.paths)),
            "selection": self.list.selected_row(), "changesOnly": self.changes_only,
            "difference": self.difference, "compare": self.report.is_some() || self.progress.is_some(),
        });
        if saved.to_string().len() <= 32 << 10 { saved } else { json!({"mode": self.mode.name()}) }
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        self.reset(cx);
        self.mode = Mode::parse(state["mode"].as_str().unwrap_or_default());
        self.paths = saved_paths(&state["paths"]).unwrap_or_default();
        self.folders = saved_paths(&state["folders"]).map(|paths| FolderVisit { paths, entries: None, list: ListModel::new(false) });
        self.difference = state["difference"] == true;
        self.changes_only = state["changesOnly"] == true;
        if state["compare"] == true && self.ready() {
            self.start(state["selection"].as_u64().and_then(|n| n.try_into().ok()), cx);
        }
        cx.invalidate();
    }

    pub fn menus(&self, _: &WindowCx) -> Vec<Menu> {
        let idle = self.progress.is_none() && self.panel.is_none();
        let file = Menu::new("File")
            .app_items(None)
            .item("New Window", "new-window")
            .keyed_as("new")
            .separator()
            .item("Choose Left…", "choose-left")
            .keyed_as("open")
            .enabled(idle)
            .item("Choose Right…", "choose-right")
            .enabled(idle)
            .item("Swap Sides", "swap")
            .enabled(idle && self.ready())
            .item("Compare Again", "refresh")
            .key("r")
            .enabled(idle && self.ready())
            .item("Stop", "stop")
            .enabled(self.progress.is_some())
            .close_quit();
        let mut view = Menu::new("View")
            .item("Files", "files")
            .checked(self.mode == Mode::Files)
            .item("Folders", "folders")
            .checked(self.mode == Mode::Folders)
            .item("Images", "images")
            .checked(self.mode == Mode::Images)
            .separator();
        view = match self.mode {
            Mode::Files => {
                let changes = matches!(self.report, Some(Report::Files(ref lines)) if !lines.binary && !lines.hunks.is_empty());
                view.item("Previous Change", "previous").keyed_as("find-previous").enabled(changes).item("Next Change", "next").keyed_as("find-again").enabled(changes)
            }
            Mode::Folders => {
                let inspect = idle && self.selected().is_some_and(Entry::can_open);
                view.item("Differences Only", "changes-only")
                    .checked(self.changes_only)
                    .enabled(idle)
                    .item("Compare as Files", "inspect-files")
                    .enabled(inspect)
                    .item("Compare as Images", "inspect-images")
                    .enabled(inspect)
            }
            Mode::Images => view.item("Show Difference", "difference").checked(self.difference).enabled(matches!(self.report, Some(Report::Images(_)))),
        };
        vec![file, view]
    }

    fn ready(&self) -> bool {
        self.paths.iter().all(|p| !p.as_os_str().is_empty())
    }

    fn cancel(&mut self, cx: &mut Cx<Self>) {
        self.stop.store(true, Ordering::Relaxed);
        self.task += 1;
        self.progress = None;
        self.sizing = false;
        if let Some(panel) = self.panel.take() {
            panel.close(cx);
        }
    }

    fn reset(&mut self, cx: &mut Cx<Self>) {
        self.cancel(cx);
        self.stop = Arc::new(AtomicBool::new(false));
        self.list = ListModel::new(false);
        self.problem = None;
        self.report = None;
        self.preview = None;
    }

    fn choose(&mut self, side: usize, cx: &mut Cx<Self>) {
        if self.progress.is_some() || self.panel.is_some() {
            return;
        }
        self.task += 1;
        self.sizing = false;
        let (task, mode) = (self.task, self.mode);
        let start = self.paths[side].parent().or_else(|| self.paths[1 - side].parent()).unwrap_or(Path::new("")).to_owned();
        self.progress = Some(tr!("Opening the file panel…").into());
        cx.work(
            move || {
                let panel = match mode {
                    Mode::Folders => FilePanel::folder(start),
                    Mode::Images => FilePanel::open(start).types(&["png", "jpg", "jpeg", "gif", "bmp", "webp", "tiff", "tif", "ico"]),
                    Mode::Files => FilePanel::open(start),
                };
                Box::new(panel.app("olo-compare"))
            },
            move |panel| Update(task, Event::Panel(side, panel)),
        );
        cx.invalidate();
    }

    fn start(&mut self, selection: Option<usize>, cx: &mut Cx<Self>) {
        self.reset(cx);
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
            let (task, mode, paths) = (self.task, self.mode, self.paths.clone());
            let notify = cx.messenger();
            let stop = self.stop.clone();
            cx.work(
                move || {
                    engine::compare(mode, &paths, &stop, |status, rows| {
                        notify.send(Update(task, Event::Progress(status, rows)));
                    })
                },
                move |result| Update(task, Event::Finished(result, selection)),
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
        let paths = self.paths.each_ref().map(|dir| dir.join(&row.path));
        let Some(Report::Folders(entries)) = self.report.take() else { return };
        self.folders = Some(FolderVisit { paths: std::mem::replace(&mut self.paths, paths), entries: Some(entries), list: self.list.clone() });
        self.mode = mode;
        self.difference = false;
        self.start(None, cx);
        cx.emit(self.mode.name().to_owned());
    }

    fn step(&mut self, forward: bool, cx: &mut Cx<Self>) {
        let Some(Report::Files(lines)) = &self.report else { return };
        if lines.hunks.is_empty() || lines.binary {
            return;
        }
        let at = self.list.selected_row().unwrap_or(0);
        let i = if forward { lines.hunks.partition_point(|n| *n <= at) % lines.hunks.len() } else { (lines.hunks.partition_point(|n| *n < at) + lines.hunks.len() - 1) % lines.hunks.len() };
        let row = lines.hunks[i];
        self.list.select_row(row);
        self.list.reveal(cx, row);
        self.list.focus(cx);
        cx.invalidate();
    }

    fn request(&self, scale: f32) -> Option<Request> {
        let width = (f32::from(self.canvas.width) * scale).round() as u32;
        let height = (f32::from(self.canvas.height) * scale).round() as u32;
        (width != 0 && height != 0).then_some(Request { room: (width, height), difference: self.difference })
    }

    fn fit(&mut self, cx: &mut Cx<Self>) {
        let Some(Report::Images(images)) = &self.report else { return };
        let Some(request) = self.request(cx.scale_factor()) else { return };
        if self.sizing || self.preview.as_ref().is_some_and(|p| p.request == request) {
            return;
        }
        self.sizing = true;
        let (task, images, stop) = (self.task, images.clone(), self.stop.clone());
        cx.work(move || images.preview(request, &stop), move |preview| Update(task, Event::Preview(preview)));
    }
}

fn saved_paths(state: &Value) -> Option<[PathBuf; 2]> {
    let parse = |value: &Value| {
        let s = value.as_str()?;
        if s.len() > 3 * 4096 + 7 || s.contains('\0') {
            return None;
        }
        let path = if s.starts_with("file:///") && !s.contains(['\r', '\n']) { olo_kit::files::uri_list_paths(s).pop()? } else { PathBuf::from(s) };
        (s.is_empty() || (path.as_os_str().len() < 4096 && path.is_absolute() && !path.components().any(|c| c == Component::ParentDir))).then_some(path)
    };
    Some([parse(&state[0])?, parse(&state[1])?])
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl View for Workspace {
    type Message = Update;

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let idle = self.progress.is_none() && self.panel.is_none();
        match command {
            "choose-left" => self.choose(0, cx),
            "choose-right" => self.choose(1, cx),
            "swap" if idle && self.ready() => {
                self.paths.swap(0, 1);
                self.start(None, cx);
            }
            "refresh" if idle && self.ready() => self.start(None, cx),
            "stop" if self.progress.is_some() => self.reset(cx),
            "previous" => self.step(false, cx),
            "next" => self.step(true, cx),
            "files" | "folders" | "images" if self.mode.name() != command => {
                self.configure(command, cx);
                cx.emit(command.to_owned());
            }
            "inspect-files" if idle => self.inspect(Some(Mode::Files), cx),
            "inspect-images" if idle => self.inspect(Some(Mode::Images), cx),
            "inspect" if idle => self.inspect(None, cx),
            "changes-only" if idle && self.mode == Mode::Folders => {
                self.changes_only = !self.changes_only;
                if self.changes_only && self.selected().is_some_and(|row| row.status == Status::Same) {
                    self.list = ListModel::new(false);
                }
            }
            "difference" if matches!(self.report, Some(Report::Images(_))) => self.difference = !self.difference,
            _ => return false,
        }
        cx.invalidate();
        true
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.cancel(cx);
    }

    fn message(&mut self, Update(task, event): Update, cx: &mut Cx<Self>) {
        if self.task != task {
            return;
        }
        match event {
            Event::Open(paths, mode) => {
                self.progress = None;
                match mode {
                    Ok(mode) => {
                        if mode != self.mode {
                            self.mode = mode;
                            cx.emit(mode.name().to_owned());
                        }
                        self.paths = paths;
                        self.start(None, cx);
                    }
                    Err(why) => self.problem = Some(why),
                }
            }
            Event::Panel(side, panel) => {
                self.progress = None;
                let owner = cx.messenger();
                let title = if side == 0 { tr!("Choose Left") } else { tr!("Choose Right") };
                self.panel = file_panel::show_here(cx, title, *panel, move |answer| {
                    owner.send(Update(task, Event::Picked(side, answer.result)));
                });
                if self.panel.is_none() {
                    self.problem = Some(tr!("Couldn’t open the file panel.").into());
                }
            }
            Event::Picked(side, result) => {
                self.panel = None;
                if let PanelResult::Chosen(path) = result {
                    self.paths[side] = path;
                    self.start(None, cx);
                }
            }
            Event::Progress(text, batch) => {
                self.progress = Some(text);
                if !batch.is_empty()
                    && let Report::Folders(rows) = self.report.get_or_insert_with(|| Report::Folders(Vec::new()))
                {
                    rows.extend(batch);
                }
            }
            Event::Finished(result, selection) => {
                self.progress = None;
                self.list = ListModel::new(false);
                match result {
                    Ok(report) => {
                        let (len, current) = match &report {
                            Report::Files(lines) => (lines.rows.len(), lines.hunks.first().copied()),
                            Report::Folders(rows) => (if self.changes_only { rows.partition_point(|r| r.status != Status::Same) } else { rows.len() }, Some(0)),
                            Report::Images(_) => (0, None),
                        };
                        if let Some(row) = selection.filter(|row| *row < len).or(current).filter(|row| *row < len) {
                            self.list.select_row(row);
                            self.list.reveal(cx, row);
                        }
                        self.report = Some(report);
                    }
                    Err(error) => {
                        self.report = None;
                        self.problem = Some(error);
                    }
                }
            }
            Event::Preview(preview) => {
                self.sizing = false;
                if preview.is_none() {
                    self.report = None;
                    self.problem = Some(tr!("Couldn’t make a preview of these images.").into());
                }
                self.preview = preview;
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.fit(cx);
        self.controls(cx)
    }
}
