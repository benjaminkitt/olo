//! Paint keeps document pixels and file panels in the native view.
//! OTalk selects a tool and its diameter.

mod bitmap;
mod canvas;
mod controls;
mod files;
mod format;
mod state;
#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    os::unix::ffi::OsStrExt as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Bounds, Child, Cx, Element, Pixels, Point, Size, View, WindowCx, file_panel,
    files::Identity,
    widgets::{ListModel, TextField, TextFieldEvent, open_alert, text_field},
};
use serde_json::{Value, json};

use bitmap::{Area, Document, Dot, History, Nib, Tool};
use files::{After, Purpose};

const ZOOMS: &[f32] = &[0., 0.25, 0.5, 1., 2., 4., 8., 16., 32.];
const WIDTHS: &[usize] = &[1, 3, 5, 9, 15, 25, 49];

struct Drag {
    start: Dot,
    last: Dot,
    before: Document,
    selection: Option<Area>,
    nib: Nib,
}

struct Job {
    label: &'static str,
    stop: Arc<AtomicBool>,
    closing: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

enum Outcome {
    Edited(Document),
    Ready(Purpose, Box<file_panel::FilePanel>),
    Loaded(Document, PathBuf, Option<Identity>),
    Saved(PathBuf, Identity, After),
    Exported,
}

enum Reply {
    Finished(Result<Outcome, String>),
    Chosen(Purpose, Box<file_panel::Answer>),
}

pub struct Message(Reply);

/// A layered painting hosted in a kit window. The owner supplies the
/// menus and forwards commands and close requests to this view.
pub struct Workspace {
    doc: Document,
    history: History,
    path: Option<PathBuf>,
    identity: Option<Identity>,
    tool: Tool,
    width: usize,
    rgb: [u8; 3],
    zoom: usize,
    pan: Point<Pixels>,
    panning: Option<Point<Pixels>>,
    picture: Cell<Option<Bounds<Pixels>>>,
    available: Size<Pixels>,
    selection: Option<Area>,
    drag: Option<Drag>,
    opacity_start: Option<Document>,
    list: ListModel,
    naming: Option<Child<TextField>>,
    job: Option<Job>,
    modal: bool,
    deferred: bool,
    close_ready: bool,
}

impl Workspace {
    pub fn new(_: &mut Cx<Self>) -> Self {
        Self {
            doc: Document::new(640, 400),
            history: History::new(false),
            path: None,
            identity: None,
            tool: Tool::Brush,
            width: 5,
            rgb: [34, 78, 162],
            zoom: 0,
            pan: Point::default(),
            panning: None,
            picture: Cell::new(None),
            available: Size::default(),
            selection: None,
            drag: None,
            opacity_start: None,
            list: ListModel::new(false),
            naming: None,
            job: None,
            modal: false,
            deferred: false,
            close_ready: false,
        }
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        if let Some((name, value)) = mode.split_once('/')
            && let Some(tool) = Tool::parse(name)
            && let Ok(width) = value.parse()
            && WIDTHS.contains(&width)
            && (self.tool, self.width) != (tool, width)
        {
            self.tool = tool;
            self.width = width;
            cx.invalidate();
        }
    }

    /// Keep the session open for edits, a layer name being typed,
    /// a file panel or worker, and a close decision still in progress.
    pub fn session_blocked(&self, _: &WindowCx) -> bool {
        self.dirty() || self.deferred || !self.ready()
    }

    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let file = self.path.as_ref().map(|path| (path.as_os_str().as_bytes(), self.identity));
        let mut value = json!({
            "dirty":self.dirty(), "rgb":self.rgb, "zoom":self.zoom,
            "draft":self.naming.as_ref().map(|f| f.read(cx).text().to_owned()),
            "selection":self.selection, "file":file,
            "pan":[f32::from(self.pan.x),f32::from(self.pan.y)]
        });
        value["document"] = self.doc.snapshot();
        value
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        let Some(doc) = Document::restored(&state["document"]) else {
            self.error("Paint couldn’t restore this painting.", cx);
            return;
        };
        let (path, identity) = state::restored_file(state).unzip();
        self.install(doc, path, identity.flatten(), state["dirty"].as_bool().unwrap_or(true));
        self.zoom = state["zoom"].as_u64().map(|n| n as usize).filter(|i| *i < ZOOMS.len()).unwrap_or(0);
        if let Ok(pan) = serde_json::from_value::<[f32; 2]>(state["pan"].clone())
            && pan.iter().all(|v| v.abs() <= 131_072.)
        {
            self.pan = olo_kit::point(olo_kit::px(pan[0]), olo_kit::px(pan[1]));
        }
        if let Ok(rgb) = serde_json::from_value(state["rgb"].clone()) {
            self.rgb = rgb;
        }
        if let Ok(area) = serde_json::from_value::<Area>(state["selection"].clone())
            && self.doc.area().contains(area.first)
            && self.doc.area().contains(area.last)
        {
            self.selection = Some(Area::between(area.first, area.last));
        }
        if let Some(text) = state["draft"].as_str().filter(|text| bitmap::Layer::valid_label(text)) {
            self.start_name(text.to_owned(), cx);
        }
        cx.invalidate();
    }

    fn start_name(&mut self, text: String, cx: &mut Cx<Self>) {
        let field = text_field(cx, |field| field.keeps_enter().name("Layer name").no_controls().max_len(48).with_text(text));
        field.update(cx, TextField::select_all_text);
        cx.subscribe(&field, |v, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Entered => v.finish_name(true, cx),
            TextFieldEvent::Changed => cx.invalidate(),
            _ => {}
        });
        field.focus(cx);
        self.naming = Some(field);
        cx.invalidate();
    }

    fn finish_name(&mut self, commit: bool, cx: &mut Cx<Self>) {
        let Some(field) = self.naming.take() else { return };
        let text = field.read(cx).text().trim().to_owned();
        if commit && !text.is_empty() && text != self.doc.current().name() && bitmap::Layer::valid_label(&text) {
            self.edit(|doc| doc.layers[doc.active].label = text);
        }
        cx.focus();
        cx.invalidate();
    }

    fn dirty(&self) -> bool {
        self.history.dirty() || self.drag.as_ref().is_some_and(|d| d.nib.tool != Tool::Select) || self.opacity_start.is_some()
    }

    fn ready(&self) -> bool {
        self.job.is_none() && self.naming.is_none() && !self.modal && !self.close_ready
    }

    fn install(&mut self, doc: Document, path: Option<PathBuf>, id: Option<Identity>, dirty: bool) {
        self.doc = doc;
        self.path = path;
        self.identity = id;
        self.selection = None;
        self.list = ListModel::new(false);
        self.naming = None;
        self.history = History::new(dirty);
        self.set_zoom(0);
    }

    fn error(&self, detail: &str, cx: &mut Cx<Self>) {
        open_alert(cx, "Paint", "stop", detail, &["OK"], |_, _| {});
    }

    fn edit(&mut self, change: impl FnOnce(&mut Document)) {
        let old = self.doc.clone();
        change(&mut self.doc);
        self.history.record(old, &self.doc);
    }

    fn finish_gesture(&mut self) {
        if let Some(drag) = self.drag.take() {
            self.history.record(drag.before, &self.doc);
        }
        if let Some(old) = self.opacity_start.take() {
            self.history.record(old, &self.doc);
        }
        self.panning = None;
    }

    fn cancel(&mut self, cx: &mut Cx<Self>) {
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Relaxed);
        } else if let Some(drag) = self.drag.take() {
            self.doc = drag.before;
            self.selection = drag.selection;
        } else {
            self.selection = None;
        }
        cx.invalidate();
    }

    fn work(&mut self, label: &'static str, cx: &mut Cx<Self>, work: impl FnOnce(&AtomicBool) -> Result<Outcome, String> + Send + 'static) {
        let stop = Arc::new(AtomicBool::new(false));
        self.job = Some(Job { label, stop: stop.clone(), closing: false });
        cx.work(move || work(&stop), |result| Message(Reply::Finished(result)));
        cx.invalidate();
    }

    fn change_pixels(&mut self, fill: Option<(Dot, Nib)>, cx: &mut Cx<Self>) {
        let mut doc = self.doc.clone();
        let area = self.selection.unwrap_or_else(|| doc.area());
        self.work(if fill.is_some() { "Filling…" } else { "Clearing…" }, cx, move |stop| {
            match fill {
                Some((at, nib)) => doc.fill(at, nib, stop)?,
                None => doc.clear(area, stop)?,
            }
            doc.prepare_tiles(stop)?;
            Ok(Outcome::Edited(doc))
        });
    }
}

impl View for Workspace {
    type Message = Message;

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.layout(cx)
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if command == "paint-stop" {
            self.cancel(cx);
            return true;
        }
        if let Some(field) = &self.naming {
            match command {
                "paint-undo" => field.update(cx, TextField::undo_step),
                "paint-redo" => field.update(cx, TextField::redo_step),
                "paint-all" => field.update(cx, TextField::select_all_text),
                "paint-name-ok" => self.finish_name(true, cx),
                "paint-name-cancel" => self.finish_name(false, cx),
                _ => return false,
            }
            return true;
        }
        if !self.ready() {
            return false;
        }
        self.finish_gesture();
        let active = self.doc.active;
        let count = self.doc.layers.len();
        match command {
            "paint-new" => self.confirm(After::New(640, 400), cx),
            "paint-square" => self.confirm(After::New(512, 512), cx),
            "paint-icon" => self.confirm(After::New(64, 64), cx),
            "paint-hd" => self.confirm(After::New(1920, 1080), cx),
            "paint-open" => self.confirm(After::Open, cx),
            "paint-save" => self.save(After::Stay, cx),
            "paint-save-as" => self.panel(Purpose::Save(After::Stay), cx),
            "paint-export" => self.panel(Purpose::Export, cx),
            "paint-undo" | "paint-redo" => self.history.step(&mut self.doc, command == "paint-redo"),
            "paint-all" => self.selection = Some(self.doc.area()),
            "paint-none" => self.selection = None,
            "paint-clear" if self.doc.current().visible => self.change_pixels(None, cx),
            "paint-add" | "paint-duplicate" if self.doc.can_add() => self.edit(|doc| doc.add(command == "paint-duplicate")),
            "paint-rename" => self.start_name(self.doc.current().name(), cx),
            "paint-remove" if count > 1 => self.edit(|doc| {
                doc.layers.remove(active);
                doc.active = active.min(count - 2);
            }),
            "paint-up" if active + 1 < count => self.edit(|doc| {
                doc.layers.swap(active, active + 1);
                doc.active += 1;
            }),
            "paint-down" if active > 0 => self.edit(|doc| {
                doc.layers.swap(active, active - 1);
                doc.active -= 1;
            }),
            "paint-visible" => self.edit(|doc| doc.layers[active].visible = !doc.layers[active].visible),
            "paint-fit" => self.set_zoom(0),
            "paint-actual" => self.set_zoom(3),
            "paint-larger" => self.zoom_step(true, cx),
            "paint-smaller" => self.zoom_step(false, cx),
            other => {
                if let Some(layer) = other.strip_prefix("paint-layer-").and_then(|s| s.parse::<usize>().ok()).filter(|i| *i < count) {
                    self.doc.active = layer;
                } else if let Some(alpha) = other.strip_prefix("paint-opacity-").and_then(|s| s.parse::<u8>().ok()).filter(|a| *a <= 100) {
                    self.edit(|doc| doc.layers[active].opacity = alpha);
                } else {
                    return false;
                }
            }
        }
        cx.invalidate();
        true
    }

    fn message(&mut self, Message(reply): Message, cx: &mut Cx<Self>) {
        match reply {
            Reply::Chosen(purpose, answer) => {
                self.modal = false;
                self.chosen(purpose, *answer, cx);
            }
            Reply::Finished(outcome) => {
                let stopped = self.job.as_ref().is_some_and(|j| j.stop.load(Ordering::Relaxed));
                let closing = self.job.take().is_some_and(|j| j.closing);
                match outcome {
                    Ok(Outcome::Saved(path, id, after)) => {
                        self.history.saved();
                        self.path = Some(path);
                        self.identity = Some(id);
                        self.proceed(if closing { After::Close } else { after }, cx);
                    }
                    _ if closing => self.confirm(After::Close, cx),
                    _ if stopped => self.cancel_close(cx),
                    Ok(Outcome::Loaded(doc, path, id)) => self.install(doc, Some(path), id, false),
                    Ok(Outcome::Edited(doc)) => self.edit(|current| *current = doc),
                    Ok(Outcome::Ready(purpose, panel)) => self.show_panel(purpose, *panel, cx),
                    Ok(Outcome::Exported) => {}
                    Err(error) => {
                        self.cancel_close(cx);
                        self.error(&error, cx);
                    }
                }
            }
        }
        cx.invalidate();
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if !active {
            self.finish_gesture();
            cx.invalidate();
        }
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if std::mem::take(&mut self.close_ready) {
            self.deferred = false;
            cx.invalidate();
            return true;
        }
        if self.deferred {
            cx.defer_close();
            return false;
        }
        if self.modal {
            return false;
        }
        self.finish_gesture();
        self.finish_name(true, cx);
        if self.job.is_none() && !self.dirty() {
            return true;
        }
        self.deferred = true;
        cx.defer_close();
        if let Some(job) = &mut self.job {
            job.closing = true;
            self.cancel(cx);
        } else {
            self.confirm(After::Close, cx);
        }
        false
    }
}
