//! Keep the current drawing until another one has loaded successfully.
//! A cancelled panel or a failed save also cancels the pending close.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Cx,
    file_panel::{self, Answer, Choice, Extensions, FilePanel, PanelResult},
    files::{Identity, display_basename},
    save_folder, tr,
    widgets::{Leaving, Unsaved, ask_to_save, open_alert},
    words,
};

use super::{
    Workspace,
    document::{Board, Drawing, Object},
    editing::{Editor, Page},
    formats, paths, storage,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum After {
    Stay,
    New,
    Requested,
    Open,
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Open,
    Save,
    Export,
    Png,
    Pdf,
    Place,
    Import,
    Combine,
    Copy,
    Cut,
    Paste,
    Prepare,
}

impl Operation {
    fn title(self) -> &'static str {
        match self {
            Self::Open => "Open Drawing",
            Self::Save => "Save Drawing",
            Self::Export => "Export SVG",
            Self::Png => "Export PNG",
            Self::Pdf => "Export PDF",
            Self::Place => "Place Image",
            Self::Import => "Import SVG",
            Self::Combine => "Combine Paths",
            Self::Copy => "Copy",
            Self::Cut => "Cut",
            Self::Paste => "Paste",
            Self::Prepare => "Open Drawing",
        }
    }

    fn panel(self, mut filename: PathBuf, dir: Option<PathBuf>) -> FilePanel {
        let dir = dir.unwrap_or_else(save_folder::documents);
        let (ext, label) = match self {
            Self::Open => return FilePanel::open(dir).types(&["olodraw", "svg"]),
            Self::Place => return FilePanel::open(dir).types(&["png", "jpg", "jpeg", "bmp", "webp", "gif", "tif", "tiff"]),
            Self::Import => return FilePanel::open(dir).types(&["svg"]),
            Self::Save => ("olodraw", "Draw (.olodraw)"),
            Self::Png => ("png", "PNG (.png)"),
            Self::Pdf => ("pdf", "PDF (.pdf)"),
            _ => ("svg", "SVG (.svg)"),
        };
        filename.set_extension(ext);
        let format = Choice { id: "format".into(), label: words::tr("Format:").into(), options: vec![(ext.into(), label.into())], value: ext.into() };
        FilePanel::save(dir, filename).format(format, vec![Extensions { option: ext.into(), extensions: vec![ext.into()], added: true }])
    }
}

pub(super) enum Reply {
    Board(io::Result<Board>),
    Prepared(io::Result<()>),
    Merged(io::Result<Object>),
    Copied(bool),
    ClipboardSent,
    Outlines(Vec<(formats::Label, Vec<paths::Contour>)>),
    Panel(FilePanel),
    Chosen(Answer),
    Opened(PathBuf, io::Result<(Drawing, Identity)>),
    Written(PathBuf, io::Result<Identity>),
}

pub struct Message(pub(super) Reply);

impl Message {
    pub(super) fn outlines(labels: Vec<(formats::Label, Vec<paths::Contour>)>) -> Self {
        Self(Reply::Outlines(labels))
    }
}

#[derive(Default)]
pub enum Pending {
    #[default]
    Idle,
    Question(After),
    Panel(Operation, After),
    Work(Operation, After, Arc<AtomicBool>),
    Closing,
}

impl Pending {
    pub(super) fn busy(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub(super) fn progress(&self) -> Option<&'static str> {
        match self {
            Self::Work(_, _, stop) if stop.load(Ordering::Acquire) => Some("Stopping…"),
            Self::Work(Operation::Open, ..) => Some("Opening drawing…"),
            Self::Work(Operation::Save, ..) => Some("Saving drawing…"),
            Self::Work(Operation::Export, ..) => Some("Exporting SVG…"),
            Self::Work(Operation::Png | Operation::Pdf, ..) => Some("Exporting drawing…"),
            Self::Work(Operation::Import | Operation::Place | Operation::Prepare, ..) => Some("Loading image…"),
            Self::Work(Operation::Combine, ..) => Some("Combining paths…"),
            Self::Work(Operation::Copy | Operation::Cut, ..) => Some("Copying objects…"),
            Self::Work(Operation::Paste, ..) => Some("Pasting objects…"),
            _ => None,
        }
    }

    pub(super) fn stop(&self) {
        if let Self::Work(_, _, stop) = self {
            stop.store(true, Ordering::Release);
        }
    }
}

impl Workspace {
    pub(super) fn name(&self) -> String {
        self.location.as_ref().and_then(|(path, _)| path.file_name()).map(display_basename).unwrap_or_else(|| words::tr("Untitled").to_owned())
    }

    /// Tracker and the host open one document in each fresh window.
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        if self.pending.busy() {
            return;
        }
        let Some(path) = files.into_iter().next().filter(|path| path.is_absolute()) else { return };
        self.editor.cancel();
        if self.finish_pen(false, cx) && self.apply_fields(cx) && self.apply_label(cx) {
            self.requested = Some(path);
            self.leave(After::Requested, cx);
        }
    }

    fn proceed(&mut self, after: After, cx: &mut Cx<Self>) {
        match after {
            After::Stay => {}
            After::Requested => {
                if let Some(path) = self.requested.take() {
                    self.run(Operation::Open, path, None, After::Stay, cx);
                }
            }
            After::New => self.show_document(Page::default(), None, cx),
            After::Open => self.choose(Operation::Open, After::Stay, cx),
            After::Close => {
                self.pending = Pending::Closing;
                cx.request_close();
            }
        }
    }

    fn show_document(&mut self, page: Page, location: Option<(PathBuf, Identity)>, cx: &mut Cx<Self>) {
        self.editor = Editor::loaded(page, false);
        self.node = None;
        self.pen = Default::default();
        self.inspector.list = olo_kit::widgets::ListModel::new(false);
        self.location = location;
        self.zoom = 0;
        self.scroll = olo_kit::ScrollHandle::new();
        self.focus.focus(cx);
        cx.invalidate();
    }

    pub(super) fn may_close(&mut self, cx: &mut Cx<Self>) -> bool {
        match self.pending {
            Pending::Closing => {
                // The host can still veto this close if its draft cannot be saved.
                self.pending = Pending::Idle;
                cx.invalidate();
                return true;
            }
            Pending::Idle => {}
            Pending::Question(After::Close) | Pending::Panel(_, After::Close) | Pending::Work(_, After::Close, _) => {
                cx.defer_close();
                return false;
            }
            _ => return false,
        }
        self.editor.cancel();
        if !self.finish_pen(false, cx) || !self.apply_fields(cx) || !self.apply_label(cx) {
            return false;
        }
        if !self.editor.dirty() {
            return true;
        }
        cx.defer_close();
        self.leave(After::Close, cx);
        false
    }

    pub(super) fn leave(&mut self, after: After, cx: &mut Cx<Self>) {
        if !self.editor.dirty() {
            return self.proceed(after, cx);
        }
        self.pending = Pending::Question(after);
        let answer = cx.listener(move |v, response: &Option<Unsaved>, cx| {
            v.pending = Pending::Idle;
            match response {
                Some(Unsaved::Save) => v.save(after, cx),
                Some(Unsaved::DontSave) => v.proceed(after, cx),
                None => cx.cancel_deferred_close(),
            }
            cx.invalidate();
        });
        let why = if after == After::Close { Leaving::Closing } else { Leaving::MovingOn };
        if ask_to_save(cx, "Draw (otalk)", &self.name(), why, answer).is_none() {
            self.pending = Pending::Idle;
            cx.cancel_deferred_close();
        }
        cx.invalidate();
    }

    pub(super) fn choose(&mut self, op: Operation, after: After, cx: &mut Cx<Self>) {
        let dir = self.location.as_ref().and_then(|(path, _)| path.parent()).map(Path::to_owned);
        let name = self.location.as_ref().and_then(|(path, _)| path.file_name()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(words::tr("Untitled")));
        self.pending = Pending::Work(op, after, Arc::default());
        cx.work(move || op.panel(name, dir), |panel| Message(Reply::Panel(panel)));
        cx.invalidate();
    }

    pub(super) fn save(&mut self, after: After, cx: &mut Cx<Self>) {
        if let Some((path, id)) = self.location.clone() {
            self.run(Operation::Save, path, Some(id), after, cx);
        } else {
            self.choose(Operation::Save, after, cx);
        }
    }

    fn run(&mut self, op: Operation, path: PathBuf, id: Option<Identity>, after: After, cx: &mut Cx<Self>) {
        let stop = Arc::new(AtomicBool::new(false));
        self.pending = Pending::Work(op, after, stop.clone());
        let drawing = self.editor.page.drawing.clone();
        let location = self.location.as_ref().map(|(_, identity)| *identity);
        cx.work(
            move || {
                let svg = path.extension().is_some_and(|s| s.eq_ignore_ascii_case("svg"));
                if matches!(op, Operation::Place | Operation::Import) || op == Operation::Open && svg {
                    let result = storage::read(&path, &stop).and_then(|(bytes, _)| formats::import(&bytes, op != Operation::Place, &stop));
                    Reply::Board(result)
                } else if op == Operation::Open {
                    Reply::Opened(path.clone(), storage::open(&path, &stop))
                } else {
                    let output = match op {
                        Operation::Save => storage::Output::Drawing,
                        Operation::Png => storage::Output::Png,
                        Operation::Pdf => storage::Output::Pdf,
                        _ => storage::Output::Svg,
                    };
                    let result = if op != Operation::Save && id.is_some() && id == location {
                        Err(io::Error::other(olo_kit::tr!("Choose a different name to keep your editable drawing.")))
                    } else {
                        storage::save(&drawing, &path, id, output, &stop)
                    };
                    Reply::Written(path, result)
                }
            },
            Message,
        );
        cx.invalidate();
    }

    pub(super) fn begin(&mut self, op: Operation, cx: &mut Cx<Self>) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        self.pending = Pending::Work(op, After::Stay, stop.clone());
        cx.invalidate();
        stop
    }
    pub(super) fn combine_paths(&mut self, op: &str, cx: &mut Cx<Self>) {
        let page = &self.editor.page;
        if page.selection.len() < 2 || !page.selection.iter().all(|&i| page.drawing.objects[i].closed()) {
            return;
        }
        let objects = page.sorted().into_iter().map(|i| page.drawing.objects[i].clone()).collect();
        let op = op.to_owned();
        let stop = self.begin(Operation::Combine, cx);
        cx.work(move || paths::combine(objects, &op, &stop), |result| Message(Reply::Merged(result)));
    }
    pub(super) fn prepare_images(&mut self, cx: &mut Cx<Self>) {
        let d = self.editor.page.drawing.clone();
        if !d.pages.iter().flat_map(|p| &p.objects).any(|o| o.image.is_some()) {
            return;
        }
        let stop = self.begin(Operation::Prepare, cx);
        cx.work(move || formats::prepare(&d, &stop), |result| Message(Reply::Prepared(result)));
    }

    pub(super) fn received(&mut self, message: Message, cx: &mut Cx<Self>) {
        if let Reply::Outlines(labels) = message.0 {
            self.outlines.extend(labels);
            self.shaping = false;
            cx.invalidate();
            return;
        }
        if matches!(&message.0, Reply::ClipboardSent) {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        let mut error = None;
        let mut warning = None;
        match (message.0, pending) {
            (Reply::Prepared(Ok(())), Pending::Work(Operation::Prepare, _, _)) => {}
            (Reply::Board(Ok(board)), Pending::Work(Operation::Open, _, stop)) if !stop.load(Ordering::Acquire) => {
                let mut d = Drawing::default();
                d.pages[0] = Arc::new(board);
                self.show_document(Page::new(d), None, cx);
                self.editor = Editor::loaded(self.editor.page.clone(), true);
            }
            (Reply::Board(Ok(mut board)), Pending::Work(op, _, stop)) if !stop.load(Ordering::Acquire) => {
                let offset = formats::fit_to_page(&mut board, self.editor.page.drawing.size(), op != Operation::Paste);
                if self.editor.edit(op.title(), |p| p.insert(board, offset)) {
                    self.choose_mode("select", true, cx);
                    self.focus.focus(cx);
                } else {
                    warning = Some(words::tr("The selection is too large for this page.").to_owned());
                }
            }
            (Reply::Merged(Ok(mut o)), Pending::Work(Operation::Combine, _, stop)) if !stop.load(Ordering::Acquire) => {
                if !self.editor.edit("Combine Paths", |p| {
                    let selected = p.selection.clone();
                    let first = *selected.iter().min().unwrap();
                    let keep: Vec<_> = (0..p.drawing.objects.len()).filter(|&i| i == first || !selected.contains(&i)).collect();
                    // Groups run from the innermost to the outermost. Preserve
                    // shared parents that still contain an unmerged sibling.
                    let mut parents = p.drawing.objects[first].groups.as_slice();
                    for &i in &selected {
                        while !p.drawing.objects[i].groups.ends_with(parents) {
                            parents = &parents[1..];
                        }
                    }
                    while !parents.is_empty() && !keep.iter().any(|&i| i != first && p.drawing.objects[i].groups.ends_with(parents)) {
                        parents = &parents[1..];
                    }
                    o.groups = parents.to_vec();
                    p.revise().objects[first] = o;
                    for obj in &mut p.revise().objects {
                        obj.links = obj.links.map(|link| link.map(|i| if selected.contains(&i) { first } else { i }));
                        if obj.links[0] == obj.links[1] && obj.links[0].is_some() {
                            obj.links[1] = None;
                        }
                    }
                    p.selection = vec![first];
                    p.apply_order(&keep);
                }) {
                    warning = Some(words::tr("The result is too complex for this page.").to_owned());
                }
            }
            (Reply::Copied(ok), Pending::Work(op, _, stop)) if !stop.load(Ordering::Acquire) => {
                if !ok {
                    warning = Some(words::tr("Draw couldn’t copy the selected objects.").to_owned());
                } else if op == Operation::Cut {
                    self.editor.edit("Cut", Page::remove_selected);
                }
            }
            (Reply::Board(Err(why)) | Reply::Merged(Err(why)) | Reply::Prepared(Err(why)), Pending::Work(_, _, stop)) if why.kind() != io::ErrorKind::Interrupted && !stop.load(Ordering::Acquire) => {
                warning = Some(why.to_string());
            }
            (Reply::Panel(panel), Pending::Work(op, after, stop)) if !stop.load(Ordering::Acquire) => {
                let to = cx.messenger();
                if file_panel::show_here(cx, op.title(), panel, move |answer| {
                    to.send(Message(Reply::Chosen(answer)));
                })
                .is_some()
                {
                    self.pending = Pending::Panel(op, after);
                } else {
                    cx.cancel_deferred_close();
                }
            }
            (Reply::Chosen(answer), Pending::Panel(op, after)) => {
                if let PanelResult::Chosen(path) = answer.result {
                    self.run(op, path, answer.replacing, after, cx);
                } else {
                    cx.cancel_deferred_close();
                }
            }
            (Reply::Opened(path, Ok((drawing, id))), Pending::Work(Operation::Open, _, stop)) if !stop.load(Ordering::Acquire) => {
                self.show_document(Page::new(drawing), Some((path, id)), cx);
            }
            (Reply::Written(path, Ok(id)), Pending::Work(op, after, stop)) => {
                if op == Operation::Save {
                    self.location = Some((path, id));
                    self.editor.saved();
                }
                if stop.load(Ordering::Acquire) {
                    cx.cancel_deferred_close();
                } else {
                    self.proceed(after, cx);
                }
            }
            (Reply::Opened(path, Err(why)) | Reply::Written(path, Err(why)), Pending::Work(op, _, _)) if why.kind() != io::ErrorKind::Interrupted => {
                error = Some((op, path, why));
            }
            _ => cx.cancel_deferred_close(),
        }
        if let Some(why) = warning {
            open_alert(cx, "Draw (otalk)", "stop", &why, &["OK"], |_, _| {});
        }
        if let Some((op, path, why)) = error {
            cx.cancel_deferred_close();
            let name = path.file_name().map(display_basename).unwrap_or_default();
            let headline = match op {
                Operation::Open => tr!("Couldn’t open “{}”.", name),
                Operation::Save => tr!("Couldn’t save “{}”.", name),
                _ => tr!("Couldn’t export “{}”.", name),
            };
            open_alert(cx, "Draw (otalk)", "stop", &format!("{headline}\n\n{why}"), &["OK"], |_, _| {});
        }
        cx.invalidate();
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.pending.stop();
    }
}
