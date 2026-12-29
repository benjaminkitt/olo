//! The name box accepts a cell address or a range. The formula bar always
//! edits the original text, whichever display the OTalk toolbar selects.

use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, Menu, ParentElement as _, Styled as _, WindowCx, clipboard, div, metrics as m, px, style, theme,
    widgets::{Button, StringView, TextControl, TextField},
};

use crate::{
    Workspace,
    formula::{Summary, Value},
    grid::HEIGHT,
    sheet::{Cell, Selection},
    work::Intent,
};

impl Workspace {
    fn field(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        [&self.location, &self.editor].into_iter().find(|field| field.is_focused(cx))
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let ready = !self.locked();
        let file = Menu::new("File")
            .app_items(None)
            .item("New", "new")
            .key("n")
            .enabled(ready)
            .item("Open…", "open")
            .key("o")
            .enabled(ready)
            .separator()
            .item("Save", "save")
            .key("s")
            .enabled(ready)
            .item("Save As…", "save-as")
            .shift_key("s")
            .enabled(ready)
            .close_quit();
        let field = self.field(cx).map(|field| field.read(cx));
        let selection = ready && field.is_none_or(|field| !field.selection().is_empty());
        let history = &self.document.history;
        let edit = if let Some(field) = field {
            Menu::new("Edit").item("Undo", "undo").key("z").enabled(field.can_undo()).item("Redo", "redo").shift_key("z").enabled(field.can_redo())
        } else {
            Menu::new("Edit")
                .item(history.undo_label(), "undo")
                .english("Undo")
                .key("z")
                .enabled(ready && history.can_undo())
                .item(history.redo_label(), "redo")
                .english("Redo")
                .shift_key("z")
                .enabled(ready && history.can_redo())
        };
        let edit = edit
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(selection)
            .item("Copy", "copy")
            .key("c")
            .enabled(selection)
            .item("Paste", "paste")
            .key("v")
            .enabled(ready && clipboard::has_text())
            .item("Clear", "clear")
            .enabled(selection)
            .separator()
            .item("Select All", "select-all")
            .key("a")
            .enabled(ready)
            .item("Go to Cell…", "go-to")
            .enabled(ready);
        let (a, b) = self.selection.corners();
        let sheet = Menu::new("Sheet")
            .item("Show Formulas", "show-formulas")
            .checked(self.formulas)
            .item("Recalculate", "recalculate")
            .enabled(ready && !self.document.sheet.formulas.is_empty())
            .separator()
            .item("Fill Down", "fill-down")
            .enabled(ready && a.row < b.row)
            .item("Fill Right", "fill-right")
            .enabled(ready && a.col < b.col)
            .separator()
            .item("Sum", "sum")
            .enabled(ready)
            .item("Average", "average")
            .enabled(ready)
            .item("Count", "count")
            .enabled(ready)
            .item("Minimum", "min")
            .enabled(ready)
            .item("Maximum", "max")
            .enabled(ready);
        vec![file, edit, sheet]
    }

    pub(super) fn perform(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if command == "show-formulas" {
            let next = if self.formulas { "values" } else { "formulas" };
            self.configure(next, cx);
            cx.emit(next.to_owned());
            return true;
        }
        if self.locked() {
            return false;
        }
        if let Some(field) = self.field(cx) {
            match command {
                "undo" | "redo" | "cut" | "copy" | "paste" | "clear" | "select-all" => {
                    field.update(cx, |f, cx| match command {
                        "undo" => f.undo_step(cx),
                        "redo" => f.redo_step(cx),
                        "copy" => f.copy_to_clipboard(),
                        "paste" => f.paste_from_clipboard(cx),
                        "select-all" => f.select_all_text(cx),
                        _ => {
                            if command == "cut" {
                                f.copy_to_clipboard();
                            }
                            if !f.selection().is_empty() {
                                f.insert("", cx);
                            }
                        }
                    });
                    return true;
                }
                _ => {}
            }
        }
        match command {
            "new" => self.leave(Intent::New, cx),
            "open" => self.leave(Intent::Open, cx),
            "save" | "save-as" => self.save(command == "save-as", Intent::Stay, cx),
            "undo" | "redo" => self.undo(command == "redo", cx),
            "cut" | "copy" => self.copy(command == "cut", cx),
            "paste" => self.paste(cx),
            "clear" => self.clear("Clear", cx),
            "select-all" => self.select(Selection { cursor: Cell::default(), anchor: self.document.sheet.last }, cx),
            "go-to" => {
                self.location.focus(cx);
                self.location.update(cx, |field, cx| field.select_all_text(cx));
            }
            "recalculate" => self.recalculate(cx),
            "fill-down" | "fill-right" => self.fill(command == "fill-down", cx),
            "sum" | "average" | "min" | "max" | "count" => self.insert_function(command, cx),
            _ => return false,
        }
        true
    }

    fn insert_function(&mut self, name: &str, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let (mut a, mut b) = self.selection.corners();
        let mut target = Cell { row: b.row + 1, col: a.col };
        if a == b && self.document.sheet.text(a).is_empty() {
            target = a;
            if a.row > 0 {
                a.row = 0;
                b.row -= 1;
            } else if a.col > 0 {
                a.col = 0;
                b.col -= 1;
            } else {
                a = a.offset(1, 0);
                b = a;
            }
        }
        if !target.valid() || !self.document.sheet.text(target).is_empty() {
            self.problem("Select a range with an empty cell below it for the result.", cx);
            return;
        }
        self.set_selection(Selection::single(target), cx);
        let prefix = format!("={}(", name.to_ascii_uppercase());
        let range = format!("{a}:{b}");
        self.editor.focus(cx);
        self.editor.update(cx, |field, cx| {
            field.replace_all(&format!("{prefix}{range})"), cx);
            field.set_selection(prefix.len()..prefix.len() + range.len(), cx);
        });
    }

    fn key(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &event.keystroke;
        let mods = &key.modifiers;
        let command = mods.control || mods.platform;
        if key.composing || mods.alt || self.editor.read(cx).is_composing() || self.location.read(cx).is_composing() {
            return;
        }
        let backwards = if mods.shift { -1 } else { 1 };
        let name = key.key.as_str();
        if name == "escape" && (self.job.is_some() || self.calculating.is_some() && self.field(cx).is_none()) {
            self.stop(cx);
        } else if self.locked() {
            return;
        } else if name == "escape" {
            self.set_selection(Selection::single(self.selection.cursor), cx);
            self.focus.focus(cx);
        } else if self.location.is_focused(cx) {
            return;
        } else if name == "tab" && !command {
            self.move_by(0, backwards, false, cx);
        } else if name == "enter" && !command {
            self.move_by(backwards, 0, false, cx);
        } else if self.editor.is_focused(cx) {
            return;
        } else if self.focus.is_focused(cx) {
            let last = self.document.sheet.last;
            let at = self.selection.cursor;
            let page = ((f32::from(self.scroll.bounds().size.height) / HEIGHT) as isize - 1).max(1);
            match name {
                "left" if !command => self.move_by(0, -1, mods.shift, cx),
                "right" if !command => self.move_by(0, 1, mods.shift, cx),
                "up" if !command => self.move_by(-1, 0, mods.shift, cx),
                "down" if !command => self.move_by(1, 0, mods.shift, cx),
                "pageup" => self.move_by(-page, 0, mods.shift, cx),
                "pagedown" => self.move_by(page, 0, mods.shift, cx),
                "home" | "end" => {
                    let col = if name == "home" { 0 } else { last.col };
                    let row = if !command {
                        at.row
                    } else if name == "home" {
                        0
                    } else {
                        last.row
                    };
                    let cursor = Cell { row, col };
                    self.select(if mods.shift { Selection { cursor, ..self.selection } } else { Selection::single(cursor) }, cx);
                }
                "delete" | "backspace" if !command => self.clear("Clear", cx),
                "f2" if !command => self.editor.focus(cx),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn reading(&self) -> (String, bool) {
        if self.selection.count() == 1 {
            return match self.value(self.selection.cursor) {
                Ok(value) => (style::one_line(&value.display()).into_owned(), false),
                Err(reason) => (reason.to_owned(), true),
            };
        }
        let (a, b) = self.selection.corners();
        let mut info = format!("{a}:{b}");
        if self.selection.count() <= 2048 {
            let mut summary = Summary::default();
            for (at, _) in self.document.sheet.range(self.selection) {
                if let Ok(value) = self.value(at) {
                    summary.add(value);
                }
            }
            if summary.count != 0 {
                info = olo_kit::tr!("{} · Sum {} · Count {}", info, Value::Number(summary.sum).display(), summary.count);
            }
        }
        (info, false)
    }

    pub(super) fn layout(&self, cx: &mut Cx<Self>) -> Element {
        let active = self.job.as_ref().or(self.calculating.as_ref());
        let row = div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap(px(m::TIGHT))
            .child(TextControl::new(cx, &self.location).width(76.))
            .child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.editor)))
            .child(Button::new("Sum").min_width(52.).enabled(!self.locked()).tip("Insert a SUM formula for the selected range.").on_click(cx.listener(|view, _, cx| view.insert_function("sum", cx))));
        let mut status = div().flex().items_center().gap(px(m::SPACING)).h(px(m::CONTROL_HEIGHT)).flex_shrink_0();
        if let Some(job) = active {
            let text = if job.progress == 0 { job.label.to_owned() } else { format!("{} {}", job.label, job.progress) };
            status = status.child(div().flex_1().min_w_0().child(StringView::new(text).cut(true)));
            if self.restoring.is_none() {
                status = status.child(Button::new("Stop").small().on_click(cx.listener(|view, _, cx| view.stop(cx))));
            }
        } else {
            let name = self.name();
            let title = if self.dirty(cx) { olo_kit::tr!("{} · Modified", name) } else { name };
            let (value, error) = self.reading();
            let mut reading = StringView::new(value).right(true).cut(true);
            if error {
                reading = reading.color(style::c(theme::palette().failure));
            }
            status = status.child(div().flex_1().min_w_0().child(StringView::new(title).cut(true).dim(true))).child(div().flex_1().min_w_0().child(reading));
        }
        div().size_full().flex().flex_col().gap(px(m::TIGHT)).capture_key_down(cx.listener(Self::key)).child(row).child(self.grid(cx)).child(status)
    }
}
