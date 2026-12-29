//! Draw edits vector documents in a native child view. Its host chooses
//! the tool and grid setting. Tool changes are the only events it emits.

mod canvas;
mod controls;
mod document;
mod editing;
mod files;
mod storage;

use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    sync::Arc,
};

use olo_kit::{
    Bounds, Child, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, Pixels, ScrollHandle, Size, Styled as _, View, WindowCx, div,
    files::Identity,
    metrics as m, px, style,
    widgets::{TextField, TextFieldEvent},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use document::{Drawing, GRID, Ink, Kind, MAX_OBJECTS, MAX_TEXT, Pt, valid_label};
use editing::{Editor, Page};
use files::Pending;

#[derive(Clone, Copy, Serialize, Deserialize)]
enum LabelTarget {
    Existing,
    New(Pt),
}

pub struct Workspace {
    editor: Editor,
    tool: Option<Kind>,
    grid: bool,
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
            editor: Editor::loaded(Page::default(), false),
            tool: Some(Kind::Rectangle),
            grid: true,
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
        let name = mode.strip_suffix(":grid").unwrap_or(mode);
        let tool = Kind::tool(name);
        let grid = name != mode;
        if (tool.is_some() || name == "select") && (tool != self.tool || grid != self.grid) {
            self.editor.cancel();
            self.tool = tool;
            self.grid = grid;
            cx.invalidate();
        }
    }

    /// A session ending now could lose a gesture, an uncommitted label,
    /// a file operation or the answer to a save question.
    pub fn session_blocked(&self, _: &WindowCx) -> bool {
        self.pending.busy() || self.editing.is_some() || self.editor.dragging() || self.editor.dirty()
    }

    /// Only the native kit handoff reads this state. A pending file
    /// operation is never replayed when the window comes back.
    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let page = self.editor.committed();
        let editing = self.editing.map(|target| (target, self.label.read(cx).text().to_owned()));
        let location = self.location.as_ref().map(|(path, id)| (path.as_os_str().as_bytes(), id));
        json!({
            "drawing": &*page.drawing, "selection": page.selection, "dirty": self.editor.dirty(),
            "ink": self.default_ink, "editing": editing, "file": location, "zoom": self.zoom
        })
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        let Ok(drawing) = serde_json::from_value::<Drawing>(state["drawing"].clone()) else { return };
        if !drawing.valid() || self.pending.busy() {
            return;
        }
        let selection = state["selection"].as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&i| i < drawing.objects.len());
        self.editor = Editor::loaded(Page { drawing: Arc::new(drawing), selection }, state["dirty"].as_bool().unwrap_or(true));
        self.default_ink = serde_json::from_value::<Ink>(state["ink"].clone()).ok().filter(|ink| ink.valid()).unwrap_or_default();
        self.zoom = state["zoom"].as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| controls::ZOOMS.contains(n)).unwrap_or_default();
        self.location = serde_json::from_value::<(Vec<u8>, Identity)>(state["file"].clone()).ok().and_then(|(name, id)| {
            if name.len() > 4096 || name.contains(&0) {
                return None;
            }
            let path = PathBuf::from(OsString::from_vec(name));
            (path.is_absolute() && path.file_name().is_some()).then_some((path, id))
        });
        self.editing = None;
        if let Ok((target, text)) = serde_json::from_value::<(LabelTarget, String)>(state["editing"].clone())
            && valid_label(&text)
            && match target {
                LabelTarget::Existing => self.editor.page.selected().is_some_and(|obj| !obj.kind.line()),
                LabelTarget::New(at) => at == at.on_page() && self.editor.page.drawing.objects.len() < MAX_OBJECTS,
            }
        {
            self.editing = Some(target);
            self.label.update(cx, |f, cx| f.set_text(text, cx));
            self.label.focus(cx);
        }
        cx.invalidate();
    }

    fn ink(&self) -> Ink {
        self.editor.page.selected().map_or(self.default_ink, |shape| shape.ink)
    }

    fn edit_label(&mut self, at: Option<Pt>, cx: &mut Cx<Self>) {
        let text = if let Some(at) = at {
            self.editing = Some(LabelTarget::New(at));
            String::new()
        } else if let Some(obj) = self.editor.page.selected().filter(|o| !o.kind.line()) {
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
        let label = field.text().trim().to_owned();
        match target {
            LabelTarget::Existing => {
                if label.is_empty() && self.editor.page.selected().is_some_and(|o| o.kind == Kind::Text) {
                    self.editor.reorder(None);
                } else {
                    self.editor.change(|obj| obj.label = label);
                }
            }
            LabelTarget::New(at) if !label.is_empty() => {
                let width = f32::from(style::text_width(label.clone(), 22., style::ui_font(FontWeight::NORMAL))).ceil() + 2. * m::TIGHT;
                self.editor.add_text(at, self.default_ink, label, width);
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
            "escape" if self.tool.is_none() => self.editor.page.selection = None,
            "escape" | "v" => tool = Some("select"),
            "r" => tool = Some("rectangle"),
            "o" => tool = Some("ellipse"),
            "d" => tool = Some("diamond"),
            "l" => tool = Some("line"),
            "a" => tool = Some("arrow"),
            "t" => tool = Some("text"),
            "delete" | "backspace" if !e.is_held => self.editor.reorder(None),
            "enter" | "f2" => self.edit_label(None, cx),
            "up" => self.editor.nudge(Pt::new(0., -step)),
            "down" => self.editor.nudge(Pt::new(0., step)),
            "left" => self.editor.nudge(Pt::new(-step, 0.)),
            "right" => self.editor.nudge(Pt::new(step, 0.)),
            _ => return,
        }
        if let Some(name) = tool {
            self.tool = Kind::tool(name);
            cx.emit(name.to_owned());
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
        }
        cx.invalidate();
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        Some(self.snapshot(cx).to_string())
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        div()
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
            }))
            .child(self.controls(cx))
            .child(self.canvas(cx))
            .child(div().pt(px(m::TIGHT)).w_full().flex_shrink_0().child(self.footer()))
    }
}

#[cfg(test)]
mod tests;
