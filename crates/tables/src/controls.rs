//! The name box accepts a cell address or a range. The formula bar always
//! edits the original text, whichever display the OTalk toolbar selects.

use olo_kit::{Child, Cx, KeyDownEvent, Menu, MenuItem, WindowCx, clipboard, style, widgets::TextField};

use crate::{
    Workspace, completion,
    data::Fill,
    format::Align,
    formula::{Summary, Value},
    grid::HEIGHT,
    inspector::Section,
    sheet::{Cell, Selection},
    work::Intent,
};

impl Workspace {
    fn field(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        [&self.location, &self.editor].into_iter().find(|field| field.is_focused(cx)).or_else(|| self.inspector.focused(cx))
    }

    // The host checks all layouts of this particular model. A script
    // can declare an inspector that appears only after a menu choice.
    pub(super) fn supports_command(&self, command: &str) -> bool {
        !matches!(command, "sidebar" | "page-setup" | "sheet-options" | "format" | "history" | "find" | "find-again" | "find-previous" | "rules" | "data" | "pivot" | "charts")
            || self.option("DocumentModel", "hasInspector")
    }

    pub(super) fn available_items(&self, menu: &mut Menu) {
        if self.option("DocumentModel", "hasInspector") {
            return;
        }
        menu.items.retain(|item| !matches!(item, MenuItem::Action(a) if !self.supports_command(&a.command)));
        while matches!(menu.items.last(), Some(MenuItem::Separator)) {
            menu.items.pop();
        }
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let ready = !self.locked() && self.importing.is_none();
        let export = Menu::new("Export")
            .item("Excel Workbook…", "export-xlsx")
            .enabled(ready)
            .item("OpenDocument Spreadsheet…", "export-ods")
            .enabled(ready)
            .item("Active Sheet as CSV…", "export-csv")
            .enabled(ready)
            .item("PDF…", "export-pdf")
            .enabled(ready);
        let file = Menu::new("File")
            .app_items(None)
            .item("New", "new")
            .key("n")
            .enabled(ready)
            .item("Open…", "open")
            .key("o")
            .enabled(ready)
            .item("Import Text…", "import-text")
            .enabled(ready)
            .separator()
            .item("Save", "save")
            .key("s")
            .enabled(ready)
            .item("Save As…", "save-as")
            .shift_key("s")
            .enabled(ready)
            .submenu(export)
            .separator()
            .item("Page Setup…", "page-setup")
            .enabled(ready)
            .item("Print…", "print")
            .key("p")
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
            .enabled(ready && self.has_part("CellAddress"));
        let edit = edit
            .separator()
            .item("Find…", "find")
            .key("f")
            .enabled(ready)
            .item("Find Again", "find-again")
            .key("g")
            .enabled(ready)
            .item("Find Previous", "find-previous")
            .shift_key("g")
            .enabled(ready)
            .item("History", "history")
            .checked(self.inspector.section == Section::History && self.inspector.pane.showing())
            .enabled(ready);
        let (a, b) = self.selection.corners();
        let active = self.document.sheet();
        let rows = Menu::new("Rows")
            .item("Insert Rows", "insert-rows")
            .enabled(ready)
            .item("Delete Rows", "delete-rows")
            .enabled(ready)
            .item("Move Up", "row-up")
            .enabled(ready && a.row > 0)
            .item("Move Down", "row-down")
            .enabled(ready && b.row + 1 < crate::sheet::ROWS)
            .separator()
            .item("Hide Rows", "hide-rows")
            .enabled(ready)
            .item("Show All Rows", "show-rows")
            .enabled(ready && !active.layout.hidden_rows.is_empty());
        let columns = Menu::new("Columns")
            .item("Insert Columns", "insert-columns")
            .enabled(ready)
            .item("Delete Columns", "delete-columns")
            .enabled(ready)
            .item("Move Left", "column-left")
            .enabled(ready && a.col > 0)
            .item("Move Right", "column-right")
            .enabled(ready && b.col + 1 < crate::sheet::COLS)
            .separator()
            .item("Hide Columns", "hide-columns")
            .enabled(ready)
            .item("Show All Columns", "show-columns")
            .enabled(ready && !active.layout.hidden_cols.is_empty());
        let freeze = Menu::new("Freeze Panes")
            .item("Above and Left of Selection", "freeze")
            .enabled(ready && self.selection.cursor != Cell::default())
            .item("Top Row", "freeze-row")
            .enabled(ready)
            .item("First Column", "freeze-column")
            .enabled(ready)
            .item("Unfreeze Panes", "unfreeze")
            .enabled(ready && active.layout.freeze != Cell::default());
        let sheet = Menu::new("Sheet")
            .item("Add Sheet", "add-sheet")
            .enabled(ready)
            .item("Duplicate Sheet", "duplicate-sheet")
            .enabled(ready)
            .item("Delete Sheet", "delete-sheet")
            .enabled(ready && self.document.book.sheets.len() > 1)
            .item("Sheet Options…", "sheet-options")
            .enabled(ready)
            .separator()
            .submenu(rows)
            .submenu(columns)
            .submenu(freeze)
            .separator()
            .item("Fill Down", "fill-down")
            .enabled(ready && a.row < b.row)
            .item("Fill Right", "fill-right")
            .enabled(ready && a.col < b.col)
            .separator()
            .item("Show Formulas", "show-formulas")
            .checked(self.formulas)
            .item("Recalculate", "recalculate")
            .enabled(ready && !active.formulas.is_empty());
        let state = active.style(self.selection.cursor);
        let fmt = Menu::new("Format")
            .item("Format Cells…", "format")
            .enabled(ready)
            .item("Bold", "bold")
            .checked(state.bold)
            .enabled(ready)
            .item("Italic", "italic")
            .checked(state.italic)
            .enabled(ready)
            .item("Underline", "underline")
            .checked(state.underline)
            .enabled(ready)
            .item("Borders", "borders")
            .checked(state.border)
            .enabled(ready)
            .separator()
            .item("Align Left", "align-left")
            .checked(state.align == Align::Left)
            .enabled(ready)
            .item("Center", "align-center")
            .checked(state.align == Align::Center)
            .enabled(ready)
            .item("Align Right", "align-right")
            .checked(state.align == Align::Right)
            .enabled(ready)
            .separator()
            .item("General", "general")
            .enabled(ready)
            .item("Number", "number")
            .enabled(ready)
            .item("Currency", "currency")
            .enabled(ready)
            .item("Percent", "percent")
            .enabled(ready)
            .item("Date", "date")
            .enabled(ready)
            .separator()
            .item("Clear Formatting", "clear-format")
            .enabled(ready && active.has_formats());
        let data = Menu::new("Data")
            .item("Sort and Filter…", "data")
            .enabled(ready)
            .item("Clear Filter", "clear-filter")
            .enabled(ready && active.layout.filter.is_some())
            .item("Validation…", "rules")
            .enabled(ready)
            .item("Pivot Table…", "pivot")
            .enabled(ready)
            .item("Refresh Pivot Table", "refresh-pivot")
            .enabled(ready && active.pivot.is_some())
            .item("Charts…", "charts")
            .enabled(ready)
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
        let view = Menu::new("View").item("Inspector", "sidebar").checked(self.inspector.pane.showing()).enabled(ready && !self.distraction_free);
        let mut menus = vec![file, edit, sheet, fmt, data, view];
        menus.retain_mut(|menu| {
            self.available_items(menu);
            !menu.items.is_empty()
        });
        olo_kit::menu::with_command_profile(menus, "olo.tables")
    }

    pub(super) fn perform(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if !self.supports_command(command) {
            return false;
        }
        if command == "show-formulas" {
            let next = if self.formulas { "values" } else { "formulas" };
            self.configure(next, cx);
            cx.emit(next.to_owned());
            return true;
        }
        if self.locked() || self.importing.is_some() {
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
            "clear" => self.clear(cx),
            "select-all" => self.select(Selection { cursor: Cell::default(), anchor: self.document.sheet().last }, cx),
            "go-to" if self.has_part("CellAddress") => {
                self.location.focus(cx);
                self.location.update(cx, |field, cx| field.select_all_text(cx));
            }
            "recalculate" => self.recalculate(cx),
            "fill-down" => self.fill(Fill::Down, cx),
            "fill-right" => self.fill(Fill::Right, cx),
            "sum" | "average" | "min" | "max" | "count" => self.insert_function(command, cx),
            _ => {
                return match self.extra_command(command, cx) {
                    Ok(handled) => handled,
                    Err(reason) => {
                        self.problem(&reason, cx);
                        true
                    }
                };
            }
        }
        true
    }

    pub(super) fn insert_function(&mut self, name: &str, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let (mut a, mut b) = self.selection.corners();
        let mut target = Cell { row: b.row + 1, col: a.col };
        if a == b && self.document.sheet().text(a).is_empty() {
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
        if !target.valid() || !self.document.sheet().text(target).is_empty() {
            self.problem("Select a range with an empty cell below it for the result.", cx);
            return;
        }
        self.set_selection(Selection::single(target), cx);
        let prefix = format!("={}(", name.to_ascii_uppercase());
        let range = format!("{a}:{b}");
        self.focus_editor(cx);
        self.editor.update(cx, |field, cx| {
            field.replace_all(&format!("{prefix}{range})"), cx);
            field.set_selection(prefix.len()..prefix.len() + range.len(), cx);
        });
    }

    pub(super) fn key(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &event.keystroke;
        let mods = &key.modifiers;
        let command = mods.control || mods.platform;
        if key.composing || self.editor.read(cx).is_composing() || self.location.read(cx).is_composing() {
            return;
        }
        let backwards = if mods.shift { -1 } else { 1 };
        let name = key.key.as_str();
        if name == "escape" && (self.job.is_some() || self.calculating.is_some() && self.field(cx).is_none()) {
            self.stop(cx);
        } else if self.locked() {
            return;
        } else if self.importing.is_some() {
            if name == "enter" && self.importing.as_ref().is_some_and(|s| s.problem.is_none() && !s.types.is_empty()) {
                self.import_text(cx);
                cx.stop_propagation();
                return;
            }
            if name != "escape" {
                return;
            }
            self.importing = None;
            self.focus.focus(cx);
            cx.invalidate();
        } else if self.inspector.focused(cx).is_some() {
            if name != "escape" {
                return;
            }
            self.focus.focus(cx);
        } else if mods.alt && name == "down" && self.focus.is_focused(cx) {
            let pos = self.scroll.bounds().center();
            self.list_popup(pos, cx);
        } else if mods.alt {
            return;
        } else if name == "escape" && !self.draft(cx) && !self.editor.is_focused(cx) && self.inspector.pane.showing() {
            self.hide_section(cx);
        } else if name == "escape" {
            self.dragging = None;
            self.set_selection(Selection::single(self.selection.cursor), cx);
            self.focus.focus(cx);
        } else if self.location.is_focused(cx) {
            return;
        } else if name == "tab"
            && !command
            && !mods.shift
            && let Some((range, text)) = self.hint(cx).and_then(|h| h.complete)
        {
            self.editor.update(cx, |f, cx| {
                f.set_selection(range, cx);
                f.insert(&text, cx);
            });
        } else if name == "tab" && !command {
            self.move_by(0, backwards, false, cx);
        } else if name == "enter" && !command {
            self.move_by(backwards, 0, false, cx);
        } else if self.editor.is_focused(cx) {
            return;
        } else if self.focus.is_focused(cx) {
            let last = self.document.sheet().last;
            let at = self.selection.cursor;
            let page = ((f32::from(self.scroll.bounds().size.height) / HEIGHT) as isize - 1).max(1);
            match name {
                "h" if command && !self.supports_command("find") => return,
                "b" | "i" | "u" | "d" | "r" | "h" if command => {
                    self.perform(
                        match name {
                            "b" => "bold",
                            "i" => "italic",
                            "u" => "underline",
                            "d" => "fill-down",
                            "r" => "fill-right",
                            _ => "find",
                        },
                        cx,
                    );
                }
                "f4" if !command => self.recalculate(cx),
                "space" if !command && self.toggle_check(cx) => {}
                "pageup" | "pagedown" if command => {
                    let n = self.document.book.sheets.len();
                    let i = (self.document.book.active + if name == "pageup" { n - 1 } else { 1 }) % n;
                    self.switch_sheet(i, cx);
                }
                "left" | "right" | "up" | "down" if command => {
                    let cursor = match name {
                        "left" => Cell { col: 0, ..at },
                        "right" => Cell { col: last.col, ..at },
                        "up" => Cell { row: 0, ..at },
                        _ => Cell { row: last.row, ..at },
                    };
                    self.select(if mods.shift { Selection { cursor, ..self.selection } } else { Selection::single(cursor) }, cx);
                }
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
                "delete" | "backspace" if !command => self.clear(cx),
                "f2" if !command => self.focus_editor(cx),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }

    pub(super) fn reading(&self, statistics: bool) -> (String, bool) {
        if self.selection.count() == 1 {
            return match self.value(self.selection.cursor) {
                Ok(value) => (style::one_line(&self.document.sheet().style(self.selection.cursor).display(&value)).into_owned(), false),
                Err(reason) => (reason.to_owned(), true),
            };
        }
        let (a, b) = self.selection.corners();
        let mut info = format!("{a}:{b}");
        if statistics && self.selection.count() <= 2048 {
            let mut summary = Summary::default();
            for (at, _) in self.document.sheet().range(self.selection) {
                if self.geometry.rows.extent(at.row) == 0. || self.geometry.cols.extent(at.col) == 0. {
                    continue;
                }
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

    pub(super) fn hint(&self, cx: &WindowCx) -> Option<completion::Hint> {
        if !self.editor.is_focused(cx) || !self.option("FormulaBar", "completion") || (!self.has_part("FormulaBar") && !self.has_part("FormulaHints")) {
            return None;
        }
        let f = self.editor.read(cx);
        let selection = f.selection();
        if !selection.is_empty() {
            return None;
        }
        completion::hint(f.text(), selection.end, &self.document.book)
    }
}
