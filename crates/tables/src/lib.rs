//! The OTalk app arranges a grid, formula tools and inspector controls.
//! The workbook keeps file access, private edits and calculations here.

mod actions;
mod agent;
mod chart;
mod clip;
mod completion;
mod controls;
mod data;
mod format;
mod formula;
mod geometry;
mod grid;
mod import;
mod inspector;
mod legacy;
mod model_view;
mod office;
mod preview;
pub use preview::preview;
mod printing;
mod references;
mod sheet;
mod storage;
mod structure;
mod work;
mod workbook;

#[cfg(test)]
mod tests;

use std::{os::unix::ffi::OsStrExt as _, path::PathBuf};

use olo_kit::{
    Child, Cx, Element, FocusHandle, ScrollHandle, TextInput, View, WindowCx,
    files::Identity,
    style,
    widgets::{TextField, TextFieldEvent, open_alert, text_field},
};
use serde_json::{Value as Json, json};

use formula::{Results, Value};
use sheet::{Cell, Document, Selection, Sheet};
use work::{Event, Intent, Job};
use workbook::Workbook;

/// The host forwards this view's menus and asks it before closing.
pub struct Workspace {
    document: Document,
    file: Option<(PathBuf, Identity)>,
    importing: Option<import::Source>,
    inspector: inspector::Inspector,
    plot: Option<chart::Plot>,
    room: olo_kit::Size<olo_kit::Pixels>,
    grid_room: olo_kit::Size<olo_kit::Pixels>,
    formulas: bool,
    distraction_free: bool,
    composition: Option<std::sync::Arc<olo_kit::parts::Part>>,
    inline_edit: bool,
    results: std::sync::Arc<Results>,
    selection: Selection,
    location: Child<TextField>,
    editor: Child<TextField>,
    focus: FocusHandle,
    shown: bool,
    scroll: ScrollHandle,
    geometry: geometry::Grid,
    dragging: Option<grid::Drag>,
    generation: u64,
    serial: u64,
    calculating: Option<Job>,
    job: Option<Job>,
    dialog: bool,
    closing: bool,
    approved: bool,
    restoring: Option<Json>,
}

pub struct Message(Event);

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        let editor = text_field(cx, |field| field.name("Formula bar").hint("Value or formula").keeps_enter().max_len(32_768));
        editor.update(cx, |field, cx| field.set_colors(Some(std::rc::Rc::new(completion::highlight)), cx));
        let location = text_field(cx, |field| field.name("Go to cell").with_text("A1").keeps_enter().max_len(128));
        cx.subscribe(&editor, |view: &mut Self, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed => cx.invalidate(),
            TextFieldEvent::Entered => view.move_by(1, 0, false, cx),
            _ => {}
        });
        cx.subscribe(&location, |view: &mut Self, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Entered) {
                view.go_to(cx);
            }
        });
        let focus = FocusHandle::new();
        focus.focus(cx);
        Self {
            document: Document::default(),
            file: None,
            importing: None,
            inspector: inspector::Inspector::new(cx),
            plot: None,
            room: Default::default(),
            grid_room: Default::default(),
            formulas: false,
            distraction_free: false,
            composition: None,
            inline_edit: false,
            results: Default::default(),
            selection: Selection::default(),
            location,
            editor,
            focus,
            shown: true,
            scroll: ScrollHandle::new(),
            geometry: Default::default(),
            dragging: None,
            generation: 0,
            serial: 0,
            calculating: None,
            job: None,
            dialog: false,
            closing: false,
            approved: false,
            restoring: None,
        }
    }

    /// Profile settings contain only panel geometry and the selected section.
    pub fn layout_preferences(&self) -> Json {
        let ui = &self.inspector;
        json!([ui.pane.width(), ui.pane.collapsed(), ui.section as usize])
    }

    pub fn restore_layout_preferences(&mut self, state: &Json, cx: &mut Cx<Self>) {
        if !state.as_array().is_some_and(|a| a.len() == 3) {
            return;
        }
        self.inspector.restore(state);
        if !self.inspector.pane.collapsed() {
            self.inspector.pane.show_pane();
            self.populate(cx);
        }
        cx.invalidate();
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        if self.inspector.mode.is_empty() && !self.inspector.pane.collapsed() {
            // A custom OTalk layer may supply only the cell display choice.
            // Keep the native section on this initial configuration.
            if matches!(mode, "values" | "formulas") || self.inspector.section.mode() == mode {
                if matches!(mode, "values" | "formulas") {
                    self.formulas = mode == "formulas";
                }
                self.inspector.mode = mode.to_owned();
                cx.invalidate();
                return;
            }
        }
        if mode == self.inspector.mode {
            return;
        }
        use inspector::Section;
        self.inspector.mode = mode.to_owned();
        match mode {
            "format" => self.show_section(Section::Format, cx),
            "sheet" => self.show_section(Section::Sheet, cx),
            "rules" => self.show_section(Section::Rules, cx),
            "find" => self.show_section(Section::Find, cx),
            "pivot" => self.show_section(Section::Pivot, cx),
            "page" => self.show_section(Section::Page, cx),
            "data" => self.show_section(Section::Data, cx),
            "charts" => self.show_section(Section::Charts, cx),
            "history" => self.show_section(Section::History, cx),
            _ => {
                self.formulas = mode == "formulas";
                self.inspector.pane.set_collapsed(true);
                self.inspector.pane.show_rest();
                cx.invalidate();
            }
        }
    }

    /// The session can end once pending file operations and save questions
    /// have finished and the sheet and formula bar have no unsaved edits.
    pub fn session_blocked(&self, cx: &WindowCx) -> bool {
        self.locked() || self.closing || self.restoring.is_some() || self.dirty(cx)
    }

    /// Returning to a sheet resumes a pending edit. Otherwise shortcuts
    /// and typing belong to the grid, independent of control tab order.
    pub fn focus_document(&mut self, cx: &mut Cx<Self>) {
        if self.draft(cx) {
            self.focus_editor(cx);
        } else {
            self.focus.focus(cx);
        }
    }

    pub fn document_paths(&self) -> Vec<PathBuf> {
        self.file.as_ref().map(|(path, _)| path.clone()).into_iter().collect()
    }

    pub fn distraction_free(&mut self, enabled: bool, cx: &mut Cx<Self>) {
        if self.distraction_free != enabled {
            self.distraction_free = enabled;
            cx.invalidate();
        }
    }

    pub fn recovery_revision(&self, cx: &WindowCx) -> Option<u64> {
        self.dirty(cx).then(|| style::key((self.document.revision(), self.editor.read(cx).written(), self.document.book.active)))
    }

    /// Recovery captures the draft without binding it to a destination.
    pub fn recovery(&self, cx: &WindowCx) -> Box<dyn FnOnce() -> Json + Send> {
        let book = self.document.book.clone();
        let mut draft = self.view_state(cx);
        Box::new(move || {
            draft["dirty"] = Json::Bool(true);
            book.snapshot_into(&mut draft);
            draft
        })
    }

    pub fn recover(&mut self, state: &Json, cx: &mut Cx<Self>) -> bool {
        if self.locked() || self.dirty(cx) || !state.is_object() || !state["workbook"].as_str().or_else(|| state["csv"].as_str()).is_some_and(|s| s.len() <= workbook::MAX_BOOK) {
            return false;
        }
        let mut draft = state.clone();
        draft["file"] = Json::Null;
        draft["history"] = Json::Null;
        draft["inspector_draft"] = Json::Null;
        draft["dirty"] = Json::Bool(true);
        self.restore(&draft, cx);
        true
    }

    fn view_state(&self, cx: &WindowCx) -> Json {
        let offset = self.scroll.offset();
        json!({
            "selection":self.selection,"scroll":[f32::from(offset.x),f32::from(offset.y)],
            "editor":self.editor.read(cx).text(),"editing":self.editor.is_focused(cx),"formulas":self.formulas,
            "distraction_free":self.distraction_free,"inspector":self.inspector.state()
        })
    }

    /// Private upgrade state. The OTalk worker only receives display choices.
    pub fn snapshot(&self, cx: &WindowCx) -> Json {
        if let Some(saved) = &self.restoring {
            return saved.clone();
        }
        let mut state = self.view_state(cx);
        state["file"] = json!(self.file.as_ref().map(|(path, stamp)| (path.as_os_str().as_bytes(), stamp)));
        state["dirty"] = Json::Bool(self.document.dirty());
        state["inspector_draft"] = self.inspector_draft(cx);
        self.document.book.snapshot_into(&mut state);
        if let Some(history) = self.document.history_snapshot() {
            state["history"] = Json::String(history);
        }
        state
    }

    pub fn restore(&mut self, state: &Json, cx: &mut Cx<Self>) {
        let native = state["workbook"].is_string();
        let Some(data) = state["workbook"].as_str().or_else(|| state["csv"].as_str()) else { return };
        self.formulas = state["formulas"].as_bool().unwrap_or(self.formulas);
        self.distraction_free = state["distraction_free"].as_bool().unwrap_or(false);
        self.inspector.restore(&state["inspector"]);
        self.restoring = Some(state.clone());
        let data = data.to_owned();
        let dirty = state["dirty"].as_bool().unwrap_or(true);
        let history = state["history"].as_str().filter(|s| s.len() <= sheet::HISTORY_LIMIT).map(str::to_owned);
        self.work("Restoring…", cx, move |progress| {
            let mut tick = |n| progress.tick(n);
            let book = if native { Workbook::decode(data.as_bytes(), &mut tick)? } else { Workbook::single(Sheet::from_csv(&data, &mut tick)?) };
            let document = Document::from_snapshot(book, dirty, history.as_deref(), &mut tick);
            Ok(work::Done::Restored(document))
        });
    }

    fn name(&self) -> String {
        self.file.as_ref().and_then(|(path, _)| path.file_name()).map_or_else(|| format!("{}.olotables", olo_kit::words::tr("Untitled")), |name| name.to_string_lossy().into_owned())
    }

    fn locked(&self) -> bool {
        self.dialog || self.job.is_some()
    }

    fn draft(&self, cx: &WindowCx) -> bool {
        self.editor.read(cx).text() != style::one_line(self.document.sheet().text(self.selection.cursor)).as_ref()
    }

    fn dirty(&self, cx: &WindowCx) -> bool {
        self.document.dirty() || self.draft(cx)
    }

    fn commit(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.locked() || self.editor.read(cx).is_composing() {
            return false;
        }
        if self.draft(cx) {
            let mut sheet = self.document.sheet().clone();
            if let Err(error) = sheet.edit(self.selection.cursor, self.editor.read(cx).text()).and_then(|_| self.document.book.fits(&sheet)) {
                self.problem(&error, cx);
                return false;
            }
            self.document.changed(sheet, self.selection, "Edit Cell", Selection::single(self.selection.cursor));
            self.recalculate(cx);
        }
        true
    }

    fn select(&mut self, selection: Selection, cx: &mut Cx<Self>) {
        if self.commit(cx) {
            self.set_selection(selection, cx);
            self.focus.focus(cx);
        }
    }

    fn set_selection(&mut self, selection: Selection, cx: &mut Cx<Self>) {
        self.inline_edit = false;
        self.selection = selection;
        let at = selection.cursor;
        let text = style::one_line(self.document.sheet().text(at));
        // A field's undo stack and any delayed paste belong to this cell.
        self.editor.update(cx, |field, cx| {
            field.clear_secret(cx);
            field.set_text(text.into_owned(), cx);
        });
        self.location.update(cx, |field, cx| {
            field.clear_secret(cx);
            field.set_text(at.to_string(), cx);
        });
        self.populate(cx);
        self.reveal(cx);
        cx.invalidate();
    }

    fn move_by(&mut self, rows: isize, cols: isize, extend: bool, cx: &mut Cx<Self>) {
        let at = self.selection.cursor;
        let next = Cell { row: self.geometry.rows.skip(at.row, rows), col: self.geometry.cols.skip(at.col, cols) };
        self.select(if extend { Selection { cursor: next, ..self.selection } } else { Selection::single(next) }, cx);
    }

    fn go_to(&mut self, cx: &mut Cx<Self>) {
        let text = self.location.read(cx).text().trim();
        if let Some(named) = self.document.book.names.get(&text.to_ascii_uppercase()).copied() {
            if self.commit(cx) {
                self.document.book.active = named.sheet;
                self.recalculate(cx);
                self.set_selection(named.range, cx);
                self.focus.focus(cx);
            }
            return;
        }
        let (a, b) = text.split_once(':').unwrap_or((text, text));
        match (formula::address(a.trim()), formula::address(b.trim())) {
            (Ok(anchor), Ok(cursor)) => self.select(Selection { anchor, cursor }, cx),
            _ => self.problem("Enter a cell such as B4 or a range such as A1:C8.", cx),
        }
    }

    fn undo(&mut self, redo: bool, cx: &mut Cx<Self>) {
        if let Some(selection) = self.document.undo(self.selection, redo) {
            self.set_selection(selection, cx);
            self.recalculate(cx);
        }
    }

    fn value(&self, at: Cell) -> Result<Value, &'static str> {
        let text = self.document.sheet().text(at);
        if text.starts_with('=') { self.results.get(&at).cloned().unwrap_or_else(|| Ok(Value::Text(if self.calculating.is_some() { "…" } else { "#STOP!" }.into()))) } else { Ok(Value::plain(text)) }
    }

    fn problem(&mut self, message: &str, cx: &mut Cx<Self>) {
        self.abandon_close(cx);
        open_alert(cx, "Tables", "stop", message, &["OK"], |_, _| {});
    }

    fn begin_typing(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.locked() {
            return false;
        }
        if !self.editor.is_focused(cx) {
            self.focus_editor(cx);
            self.editor.update(cx, |field, cx| field.select_all_text(cx));
        }
        true
    }
}

impl TextInput for Workspace {
    fn insert_text(&mut self, text: &str, cx: &mut Cx<Self>) {
        if self.begin_typing(cx) {
            self.editor.update(cx, |field, cx| field.insert_text(text, cx));
        }
    }

    fn set_marked_text(&mut self, text: &str, cx: &mut Cx<Self>) {
        if self.begin_typing(cx) {
            self.editor.update(cx, |field, cx| field.set_marked_text(text, cx));
        }
    }

    fn unmark_text(&mut self, cx: &mut Cx<Self>) {
        self.editor.update(cx, |field, cx| field.unmark_text(cx));
    }

    fn delete_marked_text(&mut self, cx: &mut Cx<Self>) {
        self.editor.update(cx, |field, cx| field.delete_marked_text(cx));
    }
}

impl View for Workspace {
    type Message = Message;

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.layout(cx)
    }

    fn message(&mut self, Message(event): Message, cx: &mut Cx<Self>) {
        self.receive(event, cx);
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        self.perform(command, cx)
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if std::mem::take(&mut self.approved) || (!self.locked() && !self.dirty(cx)) {
            // OTalk still has to save its own draft. A failed write can
            // leave this window open after Tables approves the close.
            self.closing = false;
            return true;
        }
        if self.dialog && !self.closing {
            return false;
        }
        cx.defer_close();
        self.closing = true;
        if !self.locked() {
            self.leave(Intent::Close, cx);
        }
        false
    }

    fn window_shown(&mut self, shown: bool, _: &mut Cx<Self>) {
        self.shown = shown;
    }

    fn window_activated(&mut self, active: bool, _: &mut Cx<Self>) {
        if !active {
            self.dragging = None;
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.job = None;
        self.calculating = None;
    }
}
