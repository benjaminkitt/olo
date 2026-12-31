//! OTalk supplies the layout and tool choices. Draw keeps the document,
//! input gestures and file operations here and emits only tool names.

mod agents;
mod canvas;
mod clipboard;
mod composition;
mod controls;
mod document;
mod editing;
mod files;
mod formats;
mod gestures;
mod inspector;
mod library;
mod paths;
mod pdf;
mod storage;
mod tools;
mod typography;

pub use formats::preview;
pub use tools::{paint_tool, palette_tool};

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
};

use olo_kit::{
    Bounds, Child, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, Pixels, ScrollHandle, Size, Styled as _, View, WindowCx, div,
    files::Identity,
    metrics as m, style,
    widgets::{TextField, TextFieldEvent},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use document::{Drawing, GRID, Ink, Kind, MAX_TEXT, Pt, valid_label};
use editing::{Editor, Page};
use files::Pending;
use gestures::Node;
use inspector::Inspector;
use paths::Contour;

#[derive(Clone, Copy, Serialize, Deserialize)]
enum LabelTarget {
    Existing,
    New(Pt),
}

pub struct Workspace {
    composition: Option<std::sync::Arc<olo_kit::parts::Part>>,
    editor: Editor,
    tool: Option<Kind>,
    mode: String,
    variant: bool,
    grid: bool,
    smart: bool,
    rulers: bool,
    quiet: bool,
    pen: Contour,
    extending: bool,
    node: Option<Node>,
    pan: Option<(olo_kit::Point<Pixels>, olo_kit::Point<Pixels>)>,
    inspector: Inspector,
    outlines: HashMap<formats::Label, Vec<Contour>>,
    shaping: bool,
    outlined: Option<(u64, usize)>,
    default_ink: Ink,
    editing: Option<LabelTarget>,
    label: Child<TextField>,
    location: Option<(PathBuf, Identity)>,
    pending: Pending,
    requested: Option<PathBuf>,
    focus: FocusHandle,
    zoom: u16,
    scroll: ScrollHandle,
    room: Size<Pixels>,
    viewport: Size<Pixels>,
}

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        let label = cx.new_view(|_| TextField::new().name("Label").hint("Enter a label").max_len(MAX_TEXT).no_controls().keeps_enter());
        cx.subscribe(&label, |v, event: &TextFieldEvent, cx| {
            if v.editing.is_some() && matches!(event, TextFieldEvent::Entered) {
                v.apply_label(cx);
            }
        });
        Self {
            composition: None,
            editor: Editor::loaded(Page::default(), false),
            tool: Some(Kind::Rectangle),
            mode: "rectangle".into(),
            variant: false,
            grid: true,
            smart: false,
            rulers: false,
            quiet: false,
            pen: Contour::default(),
            extending: false,
            node: None,
            pan: None,
            inspector: Inspector::new(cx),
            outlines: HashMap::new(),
            shaping: false,
            outlined: None,
            default_ink: Ink::default(),
            editing: None,
            label,
            location: None,
            pending: Pending::Idle,
            requested: None,
            focus: FocusHandle::new(),
            zoom: 0,
            scroll: ScrollHandle::new(),
            room: Size::default(),
            viewport: Size::default(),
        }
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let (name, suffix) = mode.split_once(':').unwrap_or((mode, ""));
        let grid = matches!(suffix, "grid" | "grid-smart");
        let smart = matches!(suffix, "smart" | "grid-smart");
        if grid != self.grid || smart != self.smart {
            self.grid = grid;
            self.smart = smart;
            cx.invalidate();
        }
        let base = Self::base_mode(name);
        if base != self.mode || self.variant != (name != base) {
            self.choose_mode(name, false, cx);
        }
    }

    fn base_mode(name: &str) -> &str {
        match name {
            "square" => "rectangle",
            "circle" => "ellipse",
            "straight" => "line",
            "horizontal-guide" => "guides",
            "direct" => "select",
            _ => name,
        }
    }

    fn choose_mode(&mut self, choice: &str, emit: bool, cx: &mut Cx<Self>) {
        let name = Self::base_mode(choice);
        let tool = Kind::tool(name);
        if tool.is_none() && !matches!(name, "select" | "pen" | "nodes" | "guides" | "library" | "pan") {
            return;
        }
        if !self.apply_fields(cx) {
            return;
        }
        self.editor.cancel();
        self.pan = None;
        if name != "pen" && !self.finish_pen(false, cx) {
            cx.emit("pen".to_owned());
            return;
        }
        self.node = None;
        self.tool = tool;
        self.mode = name.into();
        self.variant = choice != name;
        if name == "library" {
            self.inspector.show(4);
        }
        if name == "guides" {
            self.rulers = true;
        }
        if emit {
            cx.emit(name.to_owned());
        }
        cx.invalidate();
    }

    fn warn_page_limit(cx: &mut Cx<Self>) {
        let reason = olo_kit::words::tr("The result is too complex for this page.");
        olo_kit::widgets::open_alert(cx, "Draw (otalk)", "stop", reason, &["OK"], |_, _| {});
        cx.invalidate();
    }

    fn finish_pen(&mut self, closed: bool, cx: &mut Cx<Self>) -> bool {
        self.extending = false;
        // A page can run out of room before the final knot. Keep the
        // draft in recovery and allow Undo to shorten it after a refusal.
        if self.pen.nodes.len() >= 2 && !self.editor.commit_path(self.pen.clone(), self.default_ink, closed) {
            Self::warn_page_limit(cx);
            return false;
        }
        self.pen.nodes.clear();
        true
    }

    pub fn session_blocked(&self, _: &WindowCx) -> bool {
        self.pending.busy() || self.editing.is_some() || self.editor.dragging() || self.editor.dirty() || !self.pen.nodes.is_empty() || !self.inspector.drafts.is_empty()
    }

    pub fn document_paths(&self) -> Vec<PathBuf> {
        self.location.iter().map(|(path, _)| path.clone()).collect()
    }

    pub fn layout_preferences(&self) -> Value {
        json!({"inspector":self.inspector.layout(),"rulers":self.rulers})
    }

    pub fn restore_layout_preferences(&mut self, state: &Value, cx: &mut Cx<Self>) {
        self.inspector.restore(&state["inspector"]);
        self.rulers = state["rulers"] == true;
        cx.invalidate();
    }

    pub fn distraction_free(&mut self, enabled: bool, cx: &mut Cx<Self>) {
        self.quiet = enabled;
        cx.invalidate();
    }

    pub fn recovery_revision(&self, cx: &WindowCx) -> Option<u64> {
        if !self.editor.dirty() && self.editing.is_none() && self.pen.nodes.is_empty() && self.inspector.drafts.is_empty() {
            return None;
        }
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.editor.revision.hash(&mut h);
        self.inspector.drafts.hash(&mut h);
        self.editing.is_some().hash(&mut h);
        if self.editing.is_some() {
            self.label.read(cx).text().hash(&mut h);
        }
        self.pen.nodes.len().hash(&mut h);
        if let Some(k) = self.pen.nodes.last() {
            for p in [k.p, k.outgoing] {
                p.x.to_bits().hash(&mut h);
                p.y.to_bits().hash(&mut h);
            }
        }
        Some(h.finish())
    }

    pub fn recovery(&self, cx: &WindowCx) -> Box<dyn FnOnce() -> Value + Send> {
        let page = self.editor.committed().clone();
        let editing = self.editing.map(|target| (target, self.label.read(cx).text().to_owned()));
        let ink = self.default_ink;
        let pen = self.pen.clone();
        let zoom = self.zoom;
        let layout = self.inspector.layout();
        let fields = self.inspector.drafts.clone();
        let rulers = self.rulers;
        Box::new(move || {
            json!({
                "drawing": serde_json::to_string(&*page.drawing).ok(), "selection":page.selection, "active":page.drawing.active,
                "layer":page.layer, "ink":ink, "editing":editing, "pen":pen,
                "zoom":zoom, "layout":layout, "rulers":rulers, "fields":fields, "field_version":2
            })
        })
    }

    pub fn recover(&mut self, state: &Value, cx: &mut Cx<Self>) -> bool {
        if self.session_blocked(cx) {
            return false;
        }
        self.restore_state(state, true, cx)
    }

    /// Only the native handoff includes a destination. A recovery copy
    /// always opens as an unsaved document and must use Save As.
    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let mut state = self.recovery(cx)();
        state["dirty"] = json!(self.editor.dirty());
        state["file"] = json!(self.location.as_ref().map(|(path, id)| (path.as_os_str().as_bytes(), id)));
        state
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        self.restore_state(state, false, cx);
    }

    fn restore_state(&mut self, state: &Value, recovered: bool, cx: &mut Cx<Self>) -> bool {
        let drawing = match state["drawing"].as_str() {
            Some(s) if s.len() <= storage::MAX_BYTES as usize => serde_json::from_str::<Drawing>(s),
            Some(_) => return false,
            None => serde_json::from_value::<Drawing>(state["drawing"].clone()),
        };
        let Ok(mut drawing) = drawing else { return false };
        if !drawing.valid() || self.pending.busy() {
            return false;
        }
        drawing.active = state["active"].as_u64().map(|n| n as usize).filter(|&i| i < drawing.pages.len()).unwrap_or_default();
        let mut page = Page::new(drawing);
        page.selection = if let Some(i) = state["selection"].as_u64() { vec![i as usize] } else { serde_json::from_value(state["selection"].clone()).unwrap_or_default() };
        // Style commands follow the last selection, even when it sits behind another object.
        let mut seen = HashSet::new();
        page.selection.retain(|&i| i < page.drawing.objects.len() && page.drawing.editable(i) && seen.insert(i));
        page.layer = state["layer"].as_u64().map(|n| n as usize).filter(|&i| i < page.drawing.layers.len()).unwrap_or(page.layer);
        self.editor = Editor::loaded(page, recovered || state["dirty"].as_bool().unwrap_or(true));
        self.default_ink = serde_json::from_value::<Ink>(state["ink"].clone()).ok().filter(|ink| ink.valid()).unwrap_or_default();
        self.zoom = state["zoom"].as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| controls::ZOOMS.contains(n)).unwrap_or_default();

        self.inspector.restore(&state["layout"]);
        self.rulers = state["rulers"].as_bool().unwrap_or_default();
        self.location = if recovered {
            None
        } else {
            serde_json::from_value::<(Vec<u8>, Identity)>(state["file"].clone()).ok().and_then(|(name, id)| {
                if name.len() > 4096 || name.contains(&0) {
                    return None;
                }
                let path = PathBuf::from(OsString::from_vec(name));
                (path.is_absolute() && path.file_name().is_some()).then_some((path, id))
            })
        };
        self.pen = serde_json::from_value::<Contour>(state["pen"].clone())
            .ok()
            .filter(|c| c.nodes.len() <= document::MAX_NODES && c.nodes.iter().all(|k| k.p.finite() && k.incoming.finite() && k.outgoing.finite()))
            .unwrap_or_default();
        if !self.pen.nodes.is_empty() {
            self.choose_mode("pen", true, cx);
        }
        self.editing = None;
        if let Ok((target, text)) = serde_json::from_value::<(LabelTarget, String)>(state["editing"].clone())
            && valid_label(&text)
            && match target {
                LabelTarget::Existing => self.editor.page.single().is_some(),
                LabelTarget::New(at) => at == self.editor.page.drawing.clamp(at) && self.editor.page.can_add(),
            }
        {
            self.editing = Some(target);
            self.label.update(cx, |f, cx| f.set_text(text, cx));
            self.label.focus(cx);
        }
        if self.editing.is_none() {
            self.inspector.restore_drafts(&state["fields"], state["field_version"] != 2);
        }
        self.prepare_images(cx);
        cx.invalidate();
        true
    }

    fn shape_labels(&mut self, cx: &mut Cx<Self>) {
        let page = self.editor.committed();
        let key = (self.editor.revision, page.drawing.active);
        if self.shaping || self.outlined == Some(key) {
            return;
        }
        self.outlined = Some(key);
        let mut wanted: HashSet<_> =
            page.drawing.objects.iter().enumerate().filter(|(i, o)| page.drawing.visible(*i) && !o.label.is_empty() && o.angle != 0.).map(|(_, o)| formats::Label::for_object(o)).collect();
        self.outlines.retain(|label, _| wanted.remove(label));
        if wanted.is_empty() {
            return;
        }
        self.shaping = true;
        cx.work(
            move || {
                wanted
                    .into_iter()
                    .map(|label| {
                        let outline = label.outline();
                        (label, outline)
                    })
                    .collect()
            },
            files::Message::outlines,
        );
    }

    fn ink(&self) -> Ink {
        self.editor.page.selected().map_or(self.default_ink, |shape| shape.ink)
    }

    fn edit_label(&mut self, at: Option<Pt>, cx: &mut Cx<Self>) {
        let text = if let Some(at) = at {
            self.editing = Some(LabelTarget::New(at));
            String::new()
        } else if let Some(obj) = self.editor.page.single() {
            self.editing = Some(LabelTarget::Existing);
            obj.label.clone()
        } else {
            return;
        };
        self.label.update(cx, |f, cx| {
            f.set_text(text, cx);
            f.select_all_text(cx);
        });
        self.label.focus(cx);
        cx.invalidate();
    }

    fn cancel_label(&mut self, cx: &mut Cx<Self>) {
        self.editing = None;
        // The next label has its own Undo history. A paste still in
        // flight for this field must not end up on a different shape.
        self.label.update(cx, TextField::clear_secret);
        self.focus.focus(cx);
        cx.invalidate();
    }

    fn apply_label(&mut self, cx: &mut Cx<Self>) -> bool {
        let Some(target) = self.editing else { return true };
        let field = self.label.read(cx);
        if field.is_composing() || !valid_label(field.text()) {
            return false;
        }
        let label = if field.text().trim().is_empty() { String::new() } else { field.text().to_owned() };
        match target {
            LabelTarget::Existing => {
                if label.is_empty() && self.editor.page.selected().is_some_and(|o| o.kind == Kind::Text) {
                    self.editor.reorder(None);
                } else {
                    self.editor.change("Edit Label", |obj| obj.label.clone_from(&label));
                    if self.editor.page.single().is_none_or(|o| o.label != label) {
                        Self::warn_page_limit(cx);
                        return false;
                    }
                }
            }
            LabelTarget::New(at) if !label.is_empty() => {
                let width = f32::from(style::text_width(label.clone(), 22., style::ui_font(FontWeight::NORMAL))).ceil() + 2. * m::TIGHT;
                if !self.editor.add_text(at, self.default_ink, label, width) {
                    Self::warn_page_limit(cx);
                    return false;
                }
            }
            LabelTarget::New(_) => {}
        }
        self.cancel_label(cx);
        true
    }

    fn key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        if k.composing || k.modifiers.control || k.modifiers.alt || k.modifiers.platform {
            return;
        }
        if self.pending.busy() {
            if k.key == "escape" {
                self.pending.stop();
                cx.stop_propagation();
                cx.invalidate();
            }
            return;
        }
        if k.key == "escape" && !self.inspector.drafts.is_empty() {
            self.cancel_fields(cx);
            cx.stop_propagation();
            return;
        }
        if self.editing.is_some() {
            if k.key == "escape" {
                self.cancel_label(cx);
                cx.stop_propagation();
            }
            return;
        }
        if !self.focus.is_focused(cx) || self.editor.dragging() && k.key != "escape" {
            return;
        }
        let step = if k.modifiers.shift { GRID } else { 1. };
        let mut tool = None;
        match k.key.as_str() {
            "escape" if self.editor.dragging() => self.editor.cancel(),
            "escape" if !self.pen.nodes.is_empty() => {
                self.pen = Contour::default();
                self.extending = false;
            }
            "escape" if self.mode == "select" => self.editor.page.selection.clear(),
            "escape" | "v" => tool = Some("select"),
            "r" => tool = Some("rectangle"),
            "o" => tool = Some("ellipse"),
            "d" => tool = Some("diamond"),
            "l" => tool = Some("line"),
            "a" => tool = Some("arrow"),
            "t" => tool = Some("text"),
            "p" => tool = Some("pen"),
            "n" => tool = Some("nodes"),
            "h" => tool = Some("pan"),
            "c" => tool = Some("elbow"),
            "g" => tool = Some("guides"),
            "s" => tool = Some("library"),
            "enter" if self.mode == "pen" => {
                self.finish_pen(false, cx);
            }
            "delete" | "backspace" if self.mode == "pen" && !self.pen.nodes.is_empty() => {
                self.pen.nodes.pop();
            }
            "delete" | "backspace" if self.mode == "nodes" && self.node.is_some() => {
                if let Some(node) = self.node.take() {
                    self.editor.remove_node(node);
                }
            }
            "delete" | "backspace" if !e.is_held => self.editor.reorder(None),
            "enter" | "f2" => self.edit_label(None, cx),
            "up" => self.editor.nudge(Pt::new(0., -step)),
            "down" => self.editor.nudge(Pt::new(0., step)),
            "left" => self.editor.nudge(Pt::new(-step, 0.)),
            "right" => self.editor.nudge(Pt::new(step, 0.)),
            _ => return,
        }
        if let Some(name) = tool {
            self.choose_mode(name, true, cx);
        }
        cx.stop_propagation();
        cx.invalidate();
    }
}

impl View for Workspace {
    type Message = files::Message;

    fn message(&mut self, message: Self::Message, cx: &mut Cx<Self>) {
        self.received(message, cx);
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        self.action(command, cx)
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        self.may_close(cx)
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.pending.stop();
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if !active {
            self.editor.cancel();
            self.pan = None;
            self.extending = false;
        }
        cx.invalidate();
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        Some(self.snapshot(cx).to_string())
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.shape_labels(cx);
        let layout = div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .tab_stop()
            .on_key_down(cx.listener(Self::key))
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.room != b.size {
                    v.room = b.size;
                    cx.invalidate();
                }
            }));
        layout.child(self.composed(cx))
    }
}

#[cfg(test)]
mod tests;
