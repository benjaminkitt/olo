//! The native SQLite workspace for Databases. Only the selected mode goes to OTalk.

mod controls;
mod db;
mod editor;

use anyhow::Result;
use olo_kit::{
    Bounds, Child, Cx, Element, FocusHandle, InteractiveElement as _, KeyDownEvent, Menu, ParentElement as _, Pixels, ScrollHandle, Size, Styled as _, View, WindowCx, div,
    file_panel::{self, FilePanel, PanelResult, Verdict},
    undo,
    widgets::{ListModel, TextField, TextFieldEvent, TextView, open_alert, text_view},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use db::{Browser, Change, File, Kind, Location, Page, Record};

struct Job {
    label: &'static str,
    stop: Arc<AtomicBool>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

enum Done {
    Panel(bool, Box<FilePanel>),
    Open(Browser),
    Page(Browser),
    Query(Page),
    Saved(Location),
}

pub struct Reply(Result<Done>);

struct Recovery {
    at: Location,
    draft: Option<Change>,
    field: usize,
}

pub struct Workspace {
    focus: FocusHandle,
    area: Size<Pixels>,
    mode: &'static str,
    browser: Option<Browser>,
    job: Option<Job>,
    panel: bool,
    asking: bool,
    closing: bool,
    objects: ListModel,
    rows: ListModel,
    schema: ListModel,
    definitions: Child<TextView>,
    show_sql: bool,
    sql: Child<TextField>,
    sql_scroll: ScrollHandle,
    sql_changed: bool,
    results: Option<Page>,
    result_rows: ListModel,
    draft: Option<Change>,
    fields: ListModel,
    field: usize,
    value: Child<TextField>,
    value_scroll: ScrollHandle,
    name: Child<TextField>,
    columns: Child<TextField>,
    resume: Option<Recovery>,
    row_widths: RefCell<controls::Widths>,
    result_widths: RefCell<controls::Widths>,
}

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        let sql_scroll = ScrollHandle::new();
        let sql = cx.new_view(|_| TextField::new().name("SQL query").hint("SELECT …").max_len(4096).multiline(false).scrolled_by(&sql_scroll));
        cx.subscribe(&sql, |v: &mut Self, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Changed) {
                v.results = None;
                v.sql_changed = !v.sql.read(cx).text().is_empty();
                cx.invalidate();
            }
        });
        let value_scroll = ScrollHandle::new();
        let value = cx.new_view(|_| TextField::new().name("Value").max_len(db::MAX_VALUE + 1).multiline(false).scrolled_by(&value_scroll));
        cx.subscribe(&value, |v: &mut Self, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Changed) {
                v.value_changed(cx);
            }
        });
        let name = cx.new_view(|_| TextField::new().name("Table name").max_len(128).no_controls().keeps_enter());
        let columns = cx.new_view(|_| TextField::new().name("Columns").max_len(2048).no_controls().hint("name TEXT, price REAL").keeps_enter());
        for field in [&name, &columns] {
            cx.subscribe(field, |v: &mut Self, e: &TextFieldEvent, cx| {
                if let Some(Change::Create { name, columns }) = &mut v.draft {
                    *name = v.name.read(cx).text().to_owned();
                    *columns = v.columns.read(cx).text().to_owned();
                    if matches!(e, TextFieldEvent::Entered) {
                        v.columns.focus(cx);
                    }
                    cx.invalidate();
                }
            });
        }
        Self {
            focus: FocusHandle::new(),
            area: Size::default(),
            mode: "browse",
            browser: None,
            job: None,
            panel: false,
            asking: false,
            closing: false,
            objects: ListModel::new(false),
            rows: ListModel::new(false),
            schema: ListModel::new(false),
            show_sql: false,
            definitions: text_view(cx, |v| v.mono(true).auto_hide(true)),
            sql,
            sql_scroll,
            sql_changed: false,
            results: None,
            result_rows: ListModel::new(false),
            draft: None,
            fields: ListModel::new(false),
            field: 0,
            value,
            value_scroll,
            name,
            columns,
            resume: None,
            row_widths: RefCell::default(),
            result_widths: RefCell::default(),
        }
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let mode = match mode {
            "schema" => "schema",
            "query" => "query",
            _ => "browse",
        };
        if self.mode != mode {
            self.mode = mode;
            if self.draft.is_none() {
                self.focus_view(cx);
            }
            cx.invalidate();
        }
    }

    fn choose(&mut self, mode: &'static str, cx: &mut Cx<Self>) {
        if self.mode != mode {
            self.configure(mode, cx);
            cx.emit(mode.to_owned());
        }
    }

    fn focus_view(&self, cx: &mut Cx<Self>) {
        if self.mode == "query" && self.browser.is_some() {
            self.sql.focus(cx);
        } else {
            self.focus.focus(cx);
        }
    }

    pub fn session_blocked(&self, cx: &WindowCx) -> bool {
        !self.free() || self.sql_changed || self.sql.read(cx).is_composing()
    }

    /// Native restart state. Never include result pages or a pending write.
    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let (at, draft, field) = match &self.resume {
            Some(pending) => (Some(&pending.at), &pending.draft, pending.field),
            None => (self.browser.as_ref().map(|b| &b.at), &self.draft, self.field),
        };
        json!({"at":at, "draft":draft, "field":field,
            "sql":self.sql.read(cx).text(), "changed":self.sql_changed})
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        let Ok(at) = serde_json::from_value::<Location>(state["at"].clone()) else { return };
        if !self.free() || self.browser.is_some() || !at.file.path.is_absolute() || at.offset > i64::MAX as usize {
            return;
        }
        if let Some(sql) = state["sql"].as_str().filter(|s| s.chars().count() <= 4096) {
            self.sql_changed = state["changed"].as_bool().unwrap_or(false);
            self.sql.update(cx, |f, cx| f.set_text(sql, cx));
        }
        let draft = serde_json::from_value::<Change>(state["draft"].clone()).ok().filter(|c| !matches!(c, Change::Delete(_)));
        if draft.is_some() || self.sql_changed {
            self.resume = Some(Recovery { at: at.clone(), draft, field: state["field"].as_u64().unwrap_or_default() as usize });
        }
        self.load(at, cx);
    }

    fn busy(&self) -> bool {
        self.job.is_some() || self.panel || self.asking || self.closing
    }

    fn free(&self) -> bool {
        !self.busy() && self.draft.is_none() && self.resume.is_none()
    }

    fn run(&mut self, label: &'static str, task: impl FnOnce(&Arc<AtomicBool>) -> Result<Done> + Send + 'static, cx: &mut Cx<Self>) {
        if self.busy() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.job = Some(Job { label, stop: stop.clone() });
        self.focus.focus(cx);
        cx.invalidate();
        cx.work(move || task(&stop), Reply);
    }

    fn error(&self, message: impl AsRef<str>, cx: &mut Cx<Self>) {
        let message: String = message.as_ref().chars().take(700).collect();
        open_alert(cx, "Databases", "stop", &message, &["OK"], |_, _| {});
    }

    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        let [path] = files.as_slice() else { return };
        if self.free() && self.browser.is_none() && path.is_absolute() {
            self.open_path(path.clone(), false, cx);
        }
    }

    fn open_path(&mut self, path: PathBuf, new: bool, cx: &mut Cx<Self>) {
        self.run(
            if new { "Creating database…" } else { "Opening database…" },
            move |stop| {
                let file = if new { File::create(&path, stop)? } else { File::open(&path)? };
                db::browse(file, "", 0, stop).map(Done::Open)
            },
            cx,
        );
    }

    fn pick(&mut self, new: bool, cx: &mut Cx<Self>) {
        if !self.free() {
            return;
        }
        let dir = self.browser.as_ref().and_then(|b| b.at.file.path.parent().map(PathBuf::from));
        self.run(
            "Reading folder…",
            move |_| {
                let dir = dir.unwrap_or_else(olo_kit::save_folder::documents);
                let panel = if new {
                    FilePanel::save(dir, "Untitled.sqlite").check(|path, _| match db::unused(path) {
                        Ok(()) => Verdict::Go,
                        Err(e) => Verdict::Refuse(e.to_string().into()),
                    })
                } else {
                    FilePanel::open(dir)
                };
                Ok(Done::Panel(new, Box::new(panel)))
            },
            cx,
        );
    }

    fn show_picker(&mut self, new: bool, panel: FilePanel, cx: &mut Cx<Self>) {
        let title = if new { "New Database" } else { "Open Database" };
        let view = cx.doer();
        self.panel = file_panel::show_here(cx, title, panel, move |answer| {
            view.run(move |v, cx| {
                v.panel = false;
                cx.invalidate();
                if let PanelResult::Chosen(path) = answer.result {
                    v.open_path(path, new, cx);
                }
            });
        })
        .is_some();
        cx.invalidate();
    }

    fn load(&mut self, at: Location, cx: &mut Cx<Self>) {
        self.run("Reading database…", move |stop| db::browse(at.file, &at.name, at.offset, stop).map(Done::Page), cx);
    }

    fn select_table(&mut self, index: usize, cx: &mut Cx<Self>) {
        if !self.free() {
            return;
        }
        let Some(browser) = &self.browser else { return };
        let Some(table) = browser.tables.get(index) else { return };
        if table.name == browser.at.name {
            return;
        }
        self.load(Location { name: table.name.clone(), offset: 0, ..browser.at.clone() }, cx);
    }

    fn read_sql(&mut self, offset: usize, cx: &mut Cx<Self>) {
        let Some(db) = self.browser.as_ref().filter(|_| self.free() && self.mode == "query") else { return };
        let sql = self.sql.read(cx).text().to_owned();
        if sql.trim().is_empty() {
            return;
        }
        let file = db.at.file.clone();
        self.run("Running query…", move |stop| db::query(&file, &sql, offset, stop).map(Done::Query), cx);
    }

    fn visible_page(&self) -> Option<&Page> {
        match self.mode {
            "browse" => self.browser.as_ref()?.page.as_ref(),
            "query" => self.results.as_ref(),
            _ => None,
        }
    }

    fn turn_page(&mut self, forward: bool, cx: &mut Cx<Self>) {
        if !self.free() {
            return;
        }
        let Some(page) = self.visible_page() else { return };
        if forward && !page.more || !forward && page.offset == 0 {
            return;
        }
        let offset = if forward { page.offset + db::PAGE } else { page.offset.saturating_sub(db::PAGE) };
        if self.mode == "query" {
            self.read_sql(offset, cx);
        } else if let Some(browser) = &self.browser {
            self.load(Location { offset, ..browser.at.clone() }, cx);
        }
    }

    fn suggest_sql(&self, cx: &mut Cx<Self>) {
        if self.sql_changed {
            return;
        }
        let Some(db) = self.browser.as_ref() else { return };
        let sql = if db.at.name.is_empty() { "SELECT name, type FROM sqlite_schema ORDER BY name".into() } else { format!("SELECT * FROM \"{}\"", db.at.name.replace('"', "\"\"")) };
        self.sql.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_text(sql, cx);
        });
    }

    fn install(&mut self, browser: Browser, opening: bool, cx: &mut Cx<Self>) {
        let selected = browser.tables.iter().position(|t| t.name == browser.at.name);
        let changed = self.browser.as_ref().is_none_or(|b| b.at.name != browser.at.name || b.at.file != browser.at.file);
        if opening || changed {
            self.objects = ListModel::new(false);
            self.schema = ListModel::new(false);
        }
        if let Some(index) = selected {
            self.objects.select_row(index);
            self.objects.keep_in_sight(index);
        }
        self.rows = ListModel::new(false);
        self.row_widths = RefCell::default();
        if opening || !self.sql_changed && changed {
            self.results = None;
        }
        let definitions = browser.schema.as_ref().map(|s| s.definitions.iter().map(|(_, _, sql)| sql.as_str()).collect::<Vec<_>>().join(";\n\n")).unwrap_or_default();
        self.definitions.update(cx, |v, cx| v.set_text(definitions, None, cx));
        self.browser = Some(browser);
        self.suggest_sql(cx);
        self.focus_view(cx);
        if let Some(pending) = &self.resume
            && let Some(draft) = &pending.draft
            && (!self.browser.as_ref().is_some_and(|b| b.at.same_table(&pending.at)) || !self.valid_draft(draft))
        {
            self.error("The table has changed since the window closed. Databases left it untouched.", cx);
            return;
        }
        if let Some(Recovery { draft: Some(draft), field, .. }) = self.resume.take() {
            self.start_draft(draft, field, cx);
        }
    }
}

impl Workspace {
    fn active(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        if self.busy() {
            return None;
        }
        [&self.sql, &self.value, &self.name, &self.columns].into_iter().find(|f| f.is_focused(cx))
    }

    fn copy_source(&self, cx: &WindowCx) -> Option<(&Record, &ListModel)> {
        let model = if self.mode == "query" { &self.result_rows } else { &self.rows };
        if !self.free() || !model.is_focused(cx) {
            return None;
        }
        let page = self.visible_page()?;
        let row = page.rows.get(model.selected_row()?)?;
        (row.editable() && row.cells.len() == page.columns.len()).then_some((row, model))
    }

    fn copy_row(&self, cx: &WindowCx) -> bool {
        let Some((row, model)) = self.copy_source(cx) else { return false };
        let Some(page) = self.visible_page() else { return false };
        let columns = page.columns.iter().map(|title| olo_kit::widgets::Column::new(olo_kit::style::one_line(title).into_owned(), 0.)).collect::<Vec<_>>();
        let text = row.copied(&model.column_order(&columns));
        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text));
        true
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let free = self.free();
        let loaded = free && self.browser.is_some();
        let file = Menu::new("File")
            .app_items(None)
            .item("New Database…", "new-database")
            .keyed_as("new")
            .key("n")
            .enabled(free)
            .item("Open Database…", "open")
            .key("o")
            .enabled(free)
            .item("Save", "save")
            .key("s")
            .enabled(self.can_save())
            .item("Refresh", "refresh")
            .key("r")
            .enabled(loaded)
            .item("New Window", "new-window")
            .close_quit();
        let field = self.active(cx).map(|child| child.read(cx)).filter(|f| !f.is_composing());
        let copy = field.as_ref().is_some_and(|f| !f.selection().is_empty());
        let row_copy = self.copy_source(cx).is_some();
        let definition = free && self.mode == "schema" && self.definitions.is_focused(cx);
        let edit = undo::edit_items_named(Menu::new("Edit"), field.as_ref().filter(|f| f.can_undo()).map(|_| ""), field.as_ref().filter(|f| f.can_redo()).map(|_| ""))
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(copy)
            .item(if row_copy { "Copy Row" } else { "Copy" }, "copy")
            .key("c")
            .enabled(copy || row_copy || definition && !self.definitions.read(cx).selected_text().is_empty())
            .item("Paste", "paste")
            .key("v")
            .enabled(field.is_some() && olo_kit::clipboard::has_text())
            .separator()
            .item("Select All", "select-all")
            .key("a")
            .enabled(definition || field.is_some_and(|f| !f.text().is_empty()));
        let row = self.selected().is_some();
        let writable = self.writable();
        let table = Menu::new("Table")
            .item("New Table…", "new-table")
            .enabled(loaded)
            .separator()
            .item("Add Row…", "add-row")
            .enabled(writable)
            .item("Edit Row…", "edit-row")
            .enabled(writable && row)
            .item("Delete Row…", "delete-row")
            .enabled(writable && row)
            .separator()
            .item("Run Query", "run-query")
            .enabled(loaded && self.mode == "query" && !self.sql.read(cx).text().trim().is_empty())
            .item("Stop", "stop")
            .enabled(self.job.is_some());
        let view = Menu::new("View")
            .item("Browse", "browse")
            .checked(self.mode == "browse")
            .enabled(free)
            .item("Schema", "schema")
            .checked(self.mode == "schema")
            .enabled(free)
            .item("Query", "query")
            .checked(self.mode == "query")
            .enabled(free)
            .separator()
            .item("Previous Page", "previous-page")
            .enabled(free && self.visible_page().is_some_and(|p| p.offset > 0))
            .item("Next Page", "next-page")
            .enabled(free && self.visible_page().is_some_and(|p| p.more));
        vec![file, edit, view, table]
    }

    fn stop(&self, cx: &mut Cx<Self>) {
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Relaxed);
            cx.invalidate();
        }
    }
}

impl View for Workspace {
    type Message = Reply;

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|v, event: &KeyDownEvent, cx| {
                if event.keystroke.key == "escape" && (v.job.is_some() || v.draft.is_some()) {
                    cx.stop_propagation();
                    if v.job.is_some() {
                        v.stop(cx);
                    } else {
                        v.cancel_draft(cx);
                    }
                }
            }))
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.area != b.size {
                    v.area = b.size;
                    cx.invalidate();
                }
            }))
            .child(self.controls(cx))
    }

    fn message(&mut self, Reply(reply): Reply, cx: &mut Cx<Self>) {
        let close = std::mem::take(&mut self.closing);
        let stopped = self.job.take().is_some_and(|job| job.stop.load(Ordering::Relaxed));
        match reply {
            Ok(Done::Saved(at)) => {
                self.clear_draft(cx);
                self.results = None;
                if let Some(b) = self.browser.as_mut() {
                    b.page = None;
                    b.schema = None;
                    b.at = at.clone();
                }
                self.choose("browse", cx);
                self.load(at, cx);
            }
            _ if stopped => {
                self.sync_table();
            }
            Ok(Done::Panel(new, panel)) => self.show_picker(new, *panel, cx),
            Ok(Done::Query(results)) => {
                self.result_rows = ListModel::new(false);
                self.result_widths = RefCell::default();
                self.results = Some(results);
                self.focus_view(cx);
            }
            Ok(Done::Page(browser)) => self.install(browser, false, cx),
            Ok(Done::Open(browser)) => self.install(browser, true, cx),
            Err(e) => {
                self.sync_table();
                // SQLite repeats its message in the underlying error code.
                // Keep the column or query context and show the problem once.
                use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
                if matches!(e.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code), Some(DatabaseCorrupt | NotADatabase)) {
                    self.error("This file isn’t a readable SQLite database.", cx);
                } else {
                    self.error(e.to_string(), cx);
                }
            }
        }
        if close {
            cx.request_close();
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "new-database" => self.pick(true, cx),
            "open" => self.pick(false, cx),
            "refresh" if self.free() => {
                if let Some(b) = &self.browser {
                    self.results = None;
                    self.load(b.at.clone(), cx);
                }
            }
            "new-table" => self.new_table(cx),
            "copy" | "select-all" if self.free() && self.mode == "schema" && self.definitions.is_focused(cx) => {
                if command == "select-all" {
                    self.definitions.update(cx, TextView::select_all);
                } else {
                    let text = self.definitions.read(cx).selected_text();
                    if text.is_empty() {
                        return false;
                    }
                    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text.to_owned()));
                }
            }
            "copy-row" => return self.copy_row(cx),
            "copy" if self.active(cx).is_none() => return self.copy_row(cx),
            "add-row" => self.edit(false, cx),
            "edit-row" => self.edit(true, cx),
            "delete-row" => self.delete(cx),
            "save" => self.save(cx),
            "stop" => self.stop(cx),
            "run-query" => self.read_sql(0, cx),
            "previous-page" => self.turn_page(false, cx),
            "next-page" => self.turn_page(true, cx),
            "browse" if self.free() => self.choose("browse", cx),
            "schema" if self.free() => self.choose("schema", cx),
            "query" if self.free() => self.choose("query", cx),
            _ => {
                let Some(child) = self.active(cx) else { return false };
                return child.update(cx, |f, cx| {
                    if f.is_composing() {
                        return false;
                    }
                    match command {
                        "undo" => f.undo_step(cx),
                        "redo" => f.redo_step(cx),
                        "cut" | "copy" if !f.selection().is_empty() => {
                            f.copy_to_clipboard();
                            if command == "cut" {
                                f.insert("", cx);
                            }
                        }
                        "paste" => f.paste_from_clipboard(cx),
                        "select-all" => f.select_all_text(cx),
                        _ => return false,
                    }
                    true
                });
            }
        }
        true
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.closing {
            cx.defer_close();
            return false;
        }
        if self.panel || self.asking {
            return false;
        }
        if self.job.is_some() {
            cx.defer_close();
            self.closing = true;
            self.stop(cx);
            return false;
        }
        if self.draft.is_none() && self.resume.is_none() && !self.sql_changed {
            return true;
        }
        cx.defer_close();
        self.confirm_discard(true, cx);
        false
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.job = None;
    }
}

impl Workspace {
    fn confirm_discard(&mut self, close: bool, cx: &mut Cx<Self>) {
        if self.busy() {
            return;
        }
        let edit = self.draft.is_some() || self.resume.as_ref().is_some_and(|p| p.draft.is_some());
        let message = match (edit, self.sql_changed) {
            (true, true) => "Discard the unfinished edit and the SQL query?",
            (true, false) => "Discard the unfinished edit?",
            _ => "Discard the SQL query?",
        };
        self.closing = close;
        let answer = cx.listener(move |v, choice: &Option<usize>, cx| {
            v.asking = false;
            v.closing = false;
            if *choice == Some(0) {
                v.resume = None;
                v.clear_draft(cx);
                v.sql_changed = false;
                v.sql.update(cx, TextField::clear_secret);
                if close {
                    cx.request_close();
                } else {
                    v.suggest_sql(cx);
                }
            } else if close {
                cx.cancel_deferred_close();
            }
            cx.invalidate();
        });
        self.asking = open_alert(cx, "Databases", "warning", message, &["Discard", "Cancel"], answer).is_some();
        if close && !self.asking {
            self.closing = false;
            cx.cancel_deferred_close();
        }
        cx.invalidate();
    }

    fn sync_table(&self) {
        if let Some(b) = &self.browser
            && let Some(index) = b.tables.iter().position(|t| t.name == b.at.name)
        {
            self.objects.select_row(index);
        }
    }
}

#[cfg(test)]
mod tests;
