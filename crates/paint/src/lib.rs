//! Paint keeps document pixels and file panels in the native view.
//! OTalk composes the tools, inspector pages, canvas and status controls.

mod agent;
mod bitmap;
mod brush;
mod clipboard;
mod colors;
mod composition;
mod compositor;
mod filters;
mod layers;
mod operations;
mod options;
mod selection;
mod thumbnails;
mod tools;
mod transform;
pub use format::preview;
pub use tools::{paint_tool, tool_name};
mod canvas;
mod controls;
mod files;
mod format;
mod state;
#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    cell::Cell,
    os::unix::ffi::OsStrExt as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Bounds, Child, Cx, Element, FocusHandle, Pixels, Point, Size, View, WindowCx, file_panel,
    files::Identity,
    widgets::{ListModel, TextField, TextFieldEvent, open_alert, text_field},
};
use serde_json::{Value, json};

use bitmap::{Area, Document, Dot, History, Nib, Tool};
use brush::{Brush, Trail};
use colors::Palette;
use files::{After, Purpose};
use filters::Filter;
use layers::Lettering;
use options::{Form, Page};
use selection::Selection;

/// The built-in Paint palette, in rows of eight RGB colors.
pub const SWATCHES: &[[u8; 3]] = &controls::COLORS;

/// The name of a page in Paint’s inspector, before translation.
pub fn panel_title(section: &str) -> Option<&'static str> {
    Page::from_section(section).map(Page::title)
}

const ZOOMS: &[f32] = &[0., 0.25, 0.5, 1., 2., 4., 8., 16., 32.];
const WIDTHS: &[usize] = &[1, 3, 5, 9, 15, 25, 49];

struct Drag {
    start: Dot,
    last: Dot,
    before: Document,
    nib: Nib,
    brush: Brush,
    trail: Trail,
    clone_source: Option<Dot>,
    path: Vec<Dot>,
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
    Edited(Document, &'static str),
    Selected(Option<Selection>),
    Clipboard(Vec<u8>, Option<Document>),
    Palette(Vec<[u8; 3]>),
    Fonts(Vec<String>, Lettering, bool),
    Ready(Purpose, Box<file_panel::FilePanel>),
    Loaded(Document, PathBuf, Option<Identity>),
    Saved(PathBuf, Identity, After),
    Exported,
}

enum Reply {
    Composed,
    Finished(Result<Outcome, String>),
    Chosen(Purpose, Box<file_panel::Answer>),
}

pub struct Message(Reply);

/// A layered painting hosted in a kit window. The owner supplies the
/// menus and forwards commands and close requests to this view.
pub struct Workspace {
    composition: Option<Arc<olo_kit::parts::Part>>,
    canvas_focus: FocusHandle,
    doc: Document,
    history: History,
    generation: u64,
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
    brush: Brush,
    palette: Palette,
    clone_source: Option<Dot>,
    spray_id: u64,
    distraction_free: bool,
    grid: bool,
    smooth: bool,
    page: Page,
    side: olo_kit::widgets::SidePane,
    options: Option<Form>,
    effect: Filter,
    steps: ListModel,
    reorder: Option<usize>,
    drop_over: Option<Option<usize>>,
    navigator: Cell<Option<Bounds<Pixels>>>,
    canvas_size: Cell<Size<Pixels>>,
    scroll: olo_kit::ScrollHandle,
    drag: Option<Drag>,
    opacity_start: Option<Document>,
    list: ListModel,
    naming: Option<Child<TextField>>,
    job: Option<Job>,
    rendering: Option<compositor::Rendering>,
    presented: Option<Document>,
    modal: bool,
    deferred: bool,
    close_ready: bool,
}

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        let canvas_focus = FocusHandle::new();
        canvas_focus.focus(cx);
        Self {
            canvas_focus,
            composition: None,
            doc: Document::new(640, 400),
            history: History::new(false),
            generation: 0,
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
            brush: Brush::default(),
            palette: Palette::default(),
            clone_source: None,
            spray_id: 0,
            distraction_free: false,
            grid: true,
            smooth: true,
            page: Page::Layers,
            side: olo_kit::widgets::SidePane::new(256., 224.).first(olo_kit::widgets::Front::Rest),
            options: None,
            effect: Filter::Brightness(12),
            steps: ListModel::new(false),
            reorder: None,
            drop_over: None,
            navigator: Cell::new(None),
            canvas_size: Cell::new(Size::default()),
            scroll: olo_kit::ScrollHandle::new(),
            drag: None,
            opacity_start: None,
            list: ListModel::new(false),
            naming: None,
            job: None,
            rendering: None,
            presented: None,
            modal: false,
            deferred: false,
            close_ready: false,
        }
    }

    /// This tree describes controls. The bitmap, drafts and history
    /// remain with the same native model when an OTalk layer changes.
    pub fn set_composition(&mut self, tree: Option<Arc<olo_kit::parts::Part>>, cx: &mut Cx<Self>) {
        if self.composition != tree {
            self.composition = tree;
            if !self.available_page(self.page)
                && let Some((page, _)) = self.sections().first().copied()
            {
                self.page = page;
            }
            self.scroll = olo_kit::ScrollHandle::new();
            cx.invalidate();
        }
    }

    /// Resume a draft in its field. Otherwise the next tool key belongs
    /// to the canvas, even when an inspector comes first in the layout.
    pub fn focus_document(&mut self, cx: &mut Cx<Self>) {
        if let Some(name) = &self.naming {
            name.focus(cx);
        } else {
            match &self.options {
                Some(Form::Size { width, .. }) => width.focus(cx),
                Some(Form::Text { field, .. }) => field.focus(cx),
                None => self.canvas_focus.focus(cx),
            }
        }
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        if let Some((name, value)) = mode.split_once('/')
            && let Some(tool) = Tool::parse(name)
            && let Ok(width) = value.parse()
            && WIDTHS.contains(&width)
            && (self.tool, self.width) != (tool, width)
        {
            self.finish_gesture();
            self.tool = tool;
            self.width = width;
            if self.ready() && cx.is_focused() {
                self.canvas_focus.focus(cx);
            }
            cx.invalidate();
        }
    }

    /// Keep the session open for edits, a layer name being typed,
    /// a file panel or worker, and a close decision still in progress.
    pub fn session_blocked(&self, _: &WindowCx) -> bool {
        self.dirty() || self.deferred || !self.ready()
    }

    /// The host stores only inspector layout in the shared profile.
    /// The painting, file identity and unsaved drafts stay in the tab.
    pub fn layout_preferences(&self) -> Value {
        json!({"page":self.page,"width":self.side.width().clamp(224.,600.),"collapsed":self.side.collapsed()})
    }

    pub fn restore_layout_preferences(&mut self, state: &Value, cx: &mut Cx<Self>) {
        self.page = serde_json::from_value(state["page"].clone()).unwrap_or_default();
        let width = state["width"].as_f64().or_else(|| state["panel_width"].as_f64()).map(|n| n.clamp(224., 600.) as f32);
        self.side = self.side.clone().restored(width, state["collapsed"].as_bool().unwrap_or(false));
        cx.invalidate();
    }

    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        // The new window will never receive this gesture's mouse-up.
        // Finish it only in the handoff so the old window can continue
        // drawing or cancel if the desktop stays up.
        let mut history = Cow::Borrowed(&self.history);
        if let Some(drag) = &self.drag
            && !drag.nib.tool.selection()
        {
            history.to_mut().record(drag.before.clone(), &self.doc, drag.nib.tool.label());
        }
        if let Some(before) = &self.opacity_start {
            history.to_mut().record(before.clone(), &self.doc, "Opacity");
        }
        let file = self.path.as_ref().map(|path| (path.as_os_str().as_bytes(), self.identity));
        let mut value = json!({
            "dirty":history.dirty(), "rgb":self.rgb, "zoom":self.zoom,
            "draft":self.naming.as_ref().map(|f| f.read(cx).text().to_owned()),
            "file":file, "brush":self.brush,"palette":self.palette,
            "page":self.page,"panel_width":self.side.width(),"collapsed":self.side.collapsed(),
            "grid":self.grid,"smooth":self.smooth,
            "options":self.options.as_ref().map(|form|form.snapshot(cx)),
            "pan":[f32::from(self.pan.x),f32::from(self.pan.y)]
        });
        value["document"] = self.doc.handoff(&history);
        value
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        let dirty = state["dirty"].as_bool().unwrap_or(true);
        let Some((doc, history)) = Document::resume(&state["document"], dirty) else {
            self.error("Paint couldn’t restore this painting.", cx);
            return;
        };
        let (path, identity) = state::restored_file(state).unzip();
        self.install(doc, path, identity.flatten(), dirty);
        self.history = history;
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
            self.doc.selection = Some(Area::between(area.first, area.last).into());
        }
        if let Ok(brush) = serde_json::from_value::<Brush>(state["brush"].clone())
            && brush.valid()
        {
            self.brush = brush;
        }
        if let Ok(palette) = serde_json::from_value::<Palette>(state["palette"].clone())
            && palette.valid()
        {
            self.palette = palette;
        }
        self.restore_layout_preferences(state, cx);
        self.grid = state["grid"].as_bool().unwrap_or(true);
        self.smooth = state["smooth"].as_bool().unwrap_or(true);
        self.restore_draft(state, cx);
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
            self.edit("Rename Layer", |doc| doc.layers[doc.active].label = text);
        }
        self.canvas_focus.focus(cx);
        cx.invalidate();
    }

    fn dirty(&self) -> bool {
        self.history.dirty() || self.drag.as_ref().is_some_and(|d| !d.nib.tool.selection()) || self.opacity_start.is_some()
    }

    fn ready(&self) -> bool {
        self.job.is_none() && self.naming.is_none() && self.options.is_none() && !self.modal && !self.close_ready
    }

    fn install(&mut self, doc: Document, path: Option<PathBuf>, id: Option<Identity>, dirty: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.presented = None;
        self.doc = doc;
        self.path = path;
        self.identity = id;
        self.clone_source = None;
        self.steps = ListModel::new(false);
        self.options = None;
        self.list = ListModel::new(false);
        self.naming = None;
        self.history = History::new(dirty);
        self.set_zoom(0);
    }

    fn error(&self, detail: &str, cx: &mut Cx<Self>) {
        open_alert(cx, "Paint", "stop", detail, &["OK"], |_, _| {});
    }

    fn edit(&mut self, name: &'static str, change: impl FnOnce(&mut Document)) {
        let old = self.doc.clone();
        change(&mut self.doc);
        self.history.record(old, &self.doc, name);
    }

    fn finish_gesture(&mut self) {
        if let Some(drag) = self.drag.take() {
            if !drag.nib.tool.selection() {
                self.history.record(drag.before, &self.doc, drag.nib.tool.label());
                self.palette.remember(self.rgb);
            }
        }
        if let Some(old) = self.opacity_start.take() {
            self.history.record(old, &self.doc, "Opacity");
        }
        self.panning = None;
    }

    fn cancel(&mut self, cx: &mut Cx<Self>) {
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Relaxed);
        } else if let Some(drag) = self.drag.take() {
            self.doc = drag.before;
        } else {
            self.doc.selection = None;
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
        let mut doc = self.doc.for_worker();
        let area = doc.bounds();
        self.work(if fill.is_some() { "Filling…" } else { "Clearing…" }, cx, move |stop| {
            match fill {
                Some((at, nib)) => doc.fill(at, nib, stop)?,
                None => doc.clear(area, stop)?,
            }
            doc.prepare_edit(stop)?;
            Ok(Outcome::Edited(doc, if fill.is_some() { "Fill" } else { "Clear" }))
        });
    }
}

impl View for Workspace {
    type Message = Message;

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.update_composite(cx);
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
        if self.options.is_some() {
            return self.job.is_none() && self.form_command(command, cx);
        }
        if !self.ready() {
            return false;
        }
        self.finish_gesture();
        match command {
            "paint-new" => self.confirm(After::New(640, 400), cx),
            "paint-square" => self.confirm(After::New(512, 512), cx),
            "paint-icon" => self.confirm(After::New(64, 64), cx),
            "paint-hd" => self.confirm(After::New(1920, 1080), cx),
            "paint-open" => self.confirm(After::Open, cx),
            "paint-save" => self.save(After::Stay, cx),
            "paint-save-as" => self.panel(Purpose::Save(After::Stay), cx),
            "paint-export" => self.panel(Purpose::Export, cx),
            _ => {
                if !self.paint_command(command, cx) {
                    return false;
                }
            }
        }
        cx.invalidate();
        true
    }

    fn message(&mut self, Message(reply): Message, cx: &mut Cx<Self>) {
        match reply {
            Reply::Composed => self.publish_composite(),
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
                    Ok(Outcome::Edited(doc, name)) => {
                        self.options = None;
                        if (doc.width, doc.height) != (self.doc.width, self.doc.height) {
                            self.set_zoom(0);
                            self.clone_source = None;
                        }
                        self.edit(name, |current| *current = doc);
                    }
                    Ok(Outcome::Palette(colors)) => {
                        self.palette.colors = colors;
                        self.palette.index = 0;
                        self.show_page(Page::Color);
                    }
                    Ok(Outcome::Selected(selection)) => self.doc.selection = selection,
                    Ok(Outcome::Clipboard(bytes, cut)) => self.offer_image(bytes, cut, cx),
                    Ok(Outcome::Fonts(fonts, text, new)) => self.text_form(fonts, text, new, cx),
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
            self.reorder = None;
            self.drop_over = None;
            self.list.mark_drop(None);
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
        if self.modal || self.options.is_some() {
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
