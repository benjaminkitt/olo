//! Tables keeps the sheet, its file and the formula bar in the native view.
//! The OTalk app chooses whether the grid shows formulas or their results.

mod controls;
mod formula;
mod grid;
mod sheet;
mod storage;
mod work;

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

/// The host forwards this view's menus and asks it before closing.
pub struct Workspace {
    document: Document,
    file: Option<(PathBuf, Identity)>,
    formulas: bool,
    results: Results,
    selection: Selection,
    location: Child<TextField>,
    editor: Child<TextField>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    dragging: bool,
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
        let location = text_field(cx, |field| field.name("Go to cell").with_text("A1").keeps_enter().max_len(32));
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
            formulas: false,
            results: Results::new(),
            selection: Selection::default(),
            location,
            editor,
            focus,
            scroll: ScrollHandle::new(),
            dragging: false,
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

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let formulas = mode == "formulas";
        if self.formulas != formulas {
            self.formulas = formulas;
            cx.invalidate();
        }
    }

    /// The session can end once pending file operations and save questions
    /// have finished and the sheet and formula bar have no unsaved edits.
    pub fn session_blocked(&self, cx: &WindowCx) -> bool {
        self.locked() || self.closing || self.restoring.is_some() || self.dirty(cx)
    }

    /// Private upgrade state. The OTalk worker receives only the display mode.
    pub fn snapshot(&self, cx: &WindowCx) -> Json {
        if let Some(saved) = &self.restoring {
            return saved.clone();
        }
        let file = self.file.as_ref().map(|(path, stamp)| (path.as_os_str().as_bytes(), stamp));
        let offset = self.scroll.offset();
        json!({
            "csv": self.document.sheet.csv(),
            "dirty": self.document.dirty(),
            "file": file,
            "selection": self.selection,
            "scroll": [f32::from(offset.x), f32::from(offset.y)],
            "editor": self.editor.read(cx).text(),
            "editing": self.editor.is_focused(cx),
            "formulas": self.formulas,
        })
    }

    pub fn restore(&mut self, state: &Json, cx: &mut Cx<Self>) {
        if let Some(csv) = state["csv"].as_str() {
            self.formulas = state["formulas"].as_bool().unwrap_or(self.formulas);
            self.restoring = Some(state.clone());
            let csv = csv.to_owned();
            self.work("Restoring…", cx, move |progress| Sheet::from_csv(&csv, &mut |n| progress.tick(n)).map(work::Done::Restored));
        }
    }

    fn name(&self) -> String {
        self.file.as_ref().and_then(|(path, _)| path.file_name()).map_or_else(|| olo_kit::words::tr("Untitled.csv").to_owned(), |name| name.to_string_lossy().into_owned())
    }

    fn locked(&self) -> bool {
        self.dialog || self.job.is_some()
    }

    fn draft(&self, cx: &WindowCx) -> bool {
        self.editor.read(cx).text() != style::one_line(self.document.sheet.text(self.selection.cursor)).as_ref()
    }

    fn dirty(&self, cx: &WindowCx) -> bool {
        self.document.dirty() || self.draft(cx)
    }

    fn commit(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.locked() || self.editor.read(cx).is_composing() {
            return false;
        }
        if self.draft(cx) {
            let mut sheet = self.document.sheet.clone();
            if let Err(error) = sheet.edit(self.selection.cursor, self.editor.read(cx).text()) {
                self.problem(&error, cx);
                return false;
            }
            self.document.changed(sheet, self.selection, "Edit Cell");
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
        self.selection = selection;
        let at = selection.cursor;
        let text = style::one_line(self.document.sheet.text(at));
        // A field's undo stack and any delayed paste belong to this cell.
        self.editor.update(cx, |field, cx| {
            field.clear_secret(cx);
            field.set_text(text.into_owned(), cx);
        });
        self.location.update(cx, |field, cx| {
            field.clear_secret(cx);
            field.set_text(at.to_string(), cx);
        });
        self.reveal(cx);
        cx.invalidate();
    }

    fn move_by(&mut self, rows: isize, cols: isize, extend: bool, cx: &mut Cx<Self>) {
        let next = self.selection.cursor.offset(rows, cols);
        self.select(if extend { Selection { cursor: next, ..self.selection } } else { Selection::single(next) }, cx);
    }

    fn go_to(&mut self, cx: &mut Cx<Self>) {
        let text = self.location.read(cx).text().trim();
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
        let text = self.document.sheet.text(at);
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
            self.editor.focus(cx);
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

    fn window_activated(&mut self, active: bool, _: &mut Cx<Self>) {
        if !active {
            self.dragging = false;
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.job = None;
        self.calculating = None;
    }
}
