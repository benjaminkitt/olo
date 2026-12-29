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
    document::Drawing,
    editing::{Editor, Page},
    storage,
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
}

impl Operation {
    fn title(self) -> &'static str {
        match self {
            Self::Open => "Open Drawing",
            Self::Save => "Save Drawing",
            Self::Export => "Export SVG",
        }
    }

    fn panel(self, name: String, dir: Option<PathBuf>) -> FilePanel {
        let dir = dir.unwrap_or_else(save_folder::documents);
        if self == Self::Open {
            return FilePanel::open(dir).types(&["olodraw"]);
        }
        let (ext, label) = if self == Self::Save { ("olodraw", "Draw (.olodraw)") } else { ("svg", "SVG (.svg)") };
        let mut filename = PathBuf::from(name);
        filename.set_extension(ext);
        let format = Choice { id: "format".into(), label: words::tr("Format:").into(), options: vec![(ext.into(), label.into())], value: ext.into() };
        FilePanel::save(dir, filename.to_string_lossy()).format(format, vec![Extensions { option: ext.into(), extensions: vec![ext.into()], added: true }])
    }
}

enum Reply {
    Panel(FilePanel),
    Chosen(Answer),
    Opened(PathBuf, io::Result<(Drawing, Identity)>),
    Written(PathBuf, io::Result<Identity>),
}

pub struct Message(Reply);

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
        if self.apply_label(cx) {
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
        if !self.apply_label(cx) {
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
        let name = self.name();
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
                if op == Operation::Open {
                    let result = storage::open(&path, &stop);
                    Reply::Opened(path, result)
                } else {
                    let export = op == Operation::Export;
                    let result = if export && id.is_some() && id == location {
                        Err(io::Error::other(olo_kit::tr!("Choose a different name for the SVG to keep your editable drawing.")))
                    } else {
                        storage::save(&drawing, &path, id, export, &stop)
                    };
                    Reply::Written(path, result)
                }
            },
            Message,
        );
        cx.invalidate();
    }

    pub(super) fn received(&mut self, message: Message, cx: &mut Cx<Self>) {
        let pending = std::mem::take(&mut self.pending);
        let mut error = None;
        match (message.0, pending) {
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
                self.show_document(Page { drawing: Arc::new(drawing), selection: None }, Some((path, id)), cx);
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
        if let Some((op, path, why)) = error {
            cx.cancel_deferred_close();
            let name = path.file_name().map(display_basename).unwrap_or_default();
            let headline = match op {
                Operation::Open => tr!("Couldn’t open “{}”.", name),
                Operation::Save => tr!("Couldn’t save “{}”.", name),
                Operation::Export => tr!("Couldn’t export “{}”.", name),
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
