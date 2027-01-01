//! The native SQLite workspace for Databases. Only the selected mode goes to OTalk.

mod composition;
mod connections;
mod controls;
mod db;
mod design;
mod editor;
mod grid;
mod history;
mod notebook;
mod remote;
mod sql;
mod state;
mod tools;
mod transfer;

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
    login: Option<remote::Saved>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

enum Done {
    Panel(bool, Box<FilePanel>),
    Open(Browser),
    Choose(transfer::Pick, &'static str, Box<FilePanel>),
    Input(transfer::Input),
    ReadSql(notebook::Draft),
    SavedSql(String),
    Published,
    Copied(olo_kit::ClipboardItem),
    Report(&'static str, String),
    Maintained(&'static str, String),
    Blob(tools::Blob),
    Links(db::Relationships, bool),
    Comparison(db::Comparison),
    Connected(Browser, Option<remote::Connection>, Option<usize>),
    Staged(db::Group),
    Page(Browser, bool),
    Query(notebook::Output, bool),
    Saved(Location),
}

pub struct Reply(Result<Done>);

struct Recovery {
    at: Location,
    draft: Option<Change>,
    design: Option<design::Draft>,
    field: usize,
}

pub struct Workspace {
    focus: FocusHandle,
    area: Size<Pixels>,
    mode: &'static str,
    composition: Option<Arc<olo_kit::parts::Part>>,
    pinned: Option<&'static str>,
    browser: Option<Browser>,
    remote: Option<remote::Connection>,
    logins: remote::Logins,
    connections: Vec<connections::Source>,
    source: Option<usize>,
    grid: grid::Grid,
    history: history::History,
    detail: Child<TextView>,
    sidebar: olo_kit::widgets::SidePane,
    focus_mode: bool,
    revision: u64,
    job: Option<Job>,
    panel: bool,
    asking: bool,
    closing: bool,
    close_vote: Option<u64>,
    objects: ListModel,
    rows: ListModel,
    schema: ListModel,
    definitions: Child<TextView>,
    show_sql: bool,
    sql: Child<TextField>,
    sql_scroll: ScrollHandle,
    sql_changed: bool,
    book: notebook::Book,
    tools: tools::Tools,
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
        let (sql, sql_scroll) = notebook::editor(cx);
        let value_scroll = ScrollHandle::new();
        let value = cx.new_view(|_| TextField::new().name("Value").multiline(false).scrolled_by(&value_scroll));
        cx.subscribe(&value, Self::value_too_long);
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
                    v.revision = v.revision.wrapping_add(1);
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
            composition: None,
            pinned: None,
            browser: None,
            remote: None,
            logins: remote::Logins::default(),
            connections: Vec::new(),
            source: None,
            grid: grid::Grid::new(cx),
            history: history::History::default(),
            detail: text_view(cx, |v| v.mono(true).auto_hide(true)),
            sidebar: olo_kit::widgets::SidePane::new(196., 140.),
            focus_mode: false,
            revision: 1,
            job: None,
            panel: false,
            asking: false,
            closing: false,
            close_vote: None,
            objects: ListModel::new(false),
            rows: ListModel::new(true),
            schema: ListModel::new(false),
            show_sql: false,
            definitions: text_view(cx, |v| v.mono(true).auto_hide(true)),
            sql,
            sql_scroll,
            sql_changed: false,
            book: notebook::Book::default(),
            tools: tools::Tools::new(cx),
            result_rows: ListModel::new(true),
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
            if mode != "browse" && self.grid.inline.take().is_some() {
                self.grid.cell.update(cx, TextField::clear_secret);
                self.show_field(self.field, cx);
            }
            self.mode = mode;
            self.grid.epoch = self.grid.epoch.wrapping_add(1);
            self.grid.column = 0;
            self.revision = self.revision.wrapping_add(1);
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
        if self.mode == "query" && self.has_part("SqlEditor") {
            self.sql.focus(cx);
        } else {
            self.focus.focus(cx);
        }
    }

    pub fn session_blocked(&self, cx: &WindowCx) -> bool {
        !self.free() || self.history.dirty() || self.dirty_sql() || self.sql.read(cx).is_composing()
    }

    fn can_write(&self) -> bool {
        self.remote.is_none() && self.browser.as_ref().is_some_and(|b| !b.read_only)
    }

    fn busy(&self) -> bool {
        self.job.is_some() || self.panel || self.asking || self.closing
    }

    fn free(&self) -> bool {
        !self.busy() && self.draft.is_none() && self.resume.is_none() && !self.tools.open()
    }

    fn run(&mut self, label: &'static str, task: impl FnOnce(&Arc<AtomicBool>) -> Result<Done> + Send + 'static, cx: &mut Cx<Self>) {
        self.run_with_login(label, None, task, cx);
    }

    fn run_with_login(&mut self, label: &'static str, login: Option<remote::Saved>, task: impl FnOnce(&Arc<AtomicBool>) -> Result<Done> + Send + 'static, cx: &mut Cx<Self>) {
        if self.busy() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        if login.as_ref().is_some_and(|request| !request.live()) {
            self.error(olo_kit::tr!("This permission changed. Review it again."), cx);
            return;
        }
        self.job = Some(Job { label, stop: stop.clone(), login });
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
        if self.can_switch() && self.browser.is_none() && path.is_absolute() {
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
        if !self.can_switch() {
            return;
        }
        let dir = self.browser.as_ref().filter(|_| self.remote.is_none()).and_then(|b| b.at.file.path.parent().map(PathBuf::from));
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
        let filter = self.grid.filter.clone();
        let remote = self.remote.clone();
        self.run_with_login(
            "Reading database…",
            remote.as_ref().and_then(remote::Connection::saved_login),
            move |stop| {
                match remote {
                    Some(db) => db.browse(&at.name, at.offset, &filter, stop),
                    None => db::browse_filtered(at.file, &at.name, at.offset, &filter, stop),
                }
                .map(|db| {
                    let same = at.name == db.at.name;
                    Done::Page(db, same)
                })
            },
            cx,
        );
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
        self.grid.reset(cx);
        self.load(Location { name: table.name.clone(), offset: 0, ..browser.at.clone() }, cx);
    }

    fn visible_page(&self) -> Option<&Page> {
        match self.mode {
            "browse" => self.browser.as_ref()?.page.as_ref(),
            "query" => self.book.result(),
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
            if let Some(out) = self.book.outputs.get(self.book.selected) {
                self.fetch_query(out.source.clone(), out.plan, offset, true, cx);
            }
        } else if let Some(browser) = &self.browser {
            self.load(Location { offset, ..browser.at.clone() }, cx);
        }
    }

    fn suggest_sql(&mut self, cx: &mut Cx<Self>) {
        if self.sql_changed || self.book.editors.len() > 1 || !self.book.editors[0].title.is_empty() {
            return;
        }
        let Some(db) = self.browser.as_ref() else { return };
        let sql = if self.remote.is_some() {
            db.example.clone().unwrap_or_else(|| "SELECT 1".to_owned())
        } else if db.at.name.is_empty() {
            "SELECT name, type FROM sqlite_schema ORDER BY name".into()
        } else {
            format!("SELECT * FROM \"{}\"", db.at.name.replace('"', "\"\""))
        };
        self.book.clear_messages();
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
        self.rows = ListModel::new(true);
        self.rows.state_mut().sort = self.grid.filter.sort;
        self.grid.applied = self.grid.filter.clone();
        if browser.page.is_none() && self.grid.filter != db::Filter::default() {
            self.grid.finding = true;
        }
        self.row_widths = RefCell::default();
        if opening || !self.sql_changed && changed {
            self.book.clear_results();
        }
        let definitions = browser.schema.as_ref().map(|s| s.definitions.iter().map(|(_, _, sql)| sql.as_str()).collect::<Vec<_>>().join(";\n\n")).unwrap_or_default();
        self.definitions.update(cx, |v, cx| v.set_text(definitions, None, cx));
        if let Some(source) = self.source.and_then(|i| self.connections.get_mut(i)) {
            source.at = browser.at.clone();
            source.filter = self.grid.applied.clone();
        } else {
            self.source = Some(self.connections.len());
            self.connections.push(connections::Source { at: browser.at.clone(), remote: None, filter: self.grid.applied.clone() });
        }
        self.revision = self.revision.wrapping_add(1);
        self.browser = Some(browser);
        self.rebuild_overlay();
        self.suggest_sql(cx);
        if !self.tools.open() {
            self.focus_view(cx);
        }
        if let Some(pending) = &self.resume
            && (pending.draft.is_some() || pending.design.is_some())
            && (!self.browser.as_ref().is_some_and(|b| b.at.same_table(&pending.at) && (pending.design.is_none() || b.schema.is_some()))
                || pending.draft.as_ref().is_some_and(|draft| !self.valid_draft(draft))
                || pending.design.as_ref().is_some_and(|form| !self.can_write() || !form.valid()))
        {
            self.error("The table has changed since the window closed. Databases left it untouched.", cx);
            return;
        }
        if let Some(pending) = self.resume.take() {
            if let Some(draft) = pending.draft {
                self.start_draft(draft, pending.field, cx);
            } else if let Some(form) = pending.design {
                self.open_design(form, cx);
            }
        }
    }
}

impl Workspace {
    fn active(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        if self.busy() {
            return None;
        }
        if let Some(design) = &self.tools.designer {
            return [&design.name, &design.default].into_iter().find(|f| f.is_focused(cx));
        }
        [&self.sql, &self.value, &self.name, &self.columns, &self.grid.cell, &self.grid.search].into_iter().find(|f| f.is_focused(cx))
    }

    fn copy_source(&self, cx: &WindowCx) -> Option<(&Record, &ListModel)> {
        let model = if self.mode == "query" { &self.result_rows } else { &self.rows };
        if !self.free() || !model.is_focused(cx) {
            return None;
        }
        let page = self.visible_page()?;
        let row = self.row_at(model.selected_row()?)?;
        (row.editable() && row.cells.len() == page.columns.len()).then_some((row, model))
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let free = self.free();
        let loaded = free && self.browser.is_some();
        let file = Menu::new("File")
            .app_items(None)
            .item("New Database…", "new-database")
            .keyed_as("new")
            .key("n")
            .enabled(self.can_switch())
            .item("Open Database…", "open")
            .key("o")
            .enabled(self.can_switch())
            .item("Connect to Server…", "connect")
            .enabled(self.can_switch())
            .item("Disconnect", "disconnect")
            .enabled(loaded && self.can_switch())
            .item("Save", "save")
            .key("s")
            .enabled(self.can_save() || free && self.mode == "query" && self.sql_changed)
            .item("Refresh", "refresh")
            .key("r")
            .enabled(loaded)
            .item("New Window", "new-window")
            .close_quit();
        let field = self.active(cx).map(|child| child.read(cx)).filter(|f| !f.is_composing());
        let copy = field.as_ref().is_some_and(|f| !f.selection().is_empty());
        let row_copy = self.copy_source(cx).is_some();
        let definition = free && self.mode == "schema" && self.definitions.is_focused(cx);
        let detail = (self.tools.open() || self.history.showing) && self.detail.is_focused(cx);
        let operation = free && self.history.showing && self.history.selection.as_ref().and_then(ListModel::selected_row).is_some();
        let mut undo_name = field.as_ref().filter(|f| f.can_undo()).map(|_| "");
        let mut redo_name = field.as_ref().filter(|f| f.can_redo()).map(|_| "");
        if free && field.is_none() && !self.history.detached {
            undo_name = self.history.undo_name();
            redo_name = self.history.redo_name();
        }
        let edit = undo::edit_items_named(Menu::new("Edit"), undo_name, redo_name)
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(copy)
            .item(if row_copy { "Copy Row" } else { "Copy" }, "copy")
            .key("c")
            .enabled(copy || row_copy || operation || detail && !self.detail.read(cx).selected_text().is_empty() || definition && !self.definitions.read(cx).selected_text().is_empty())
            .item("Paste", "paste")
            .key("v")
            .enabled(if field.is_some() { olo_kit::clipboard::has_text() } else { self.writable() && grid::can_paste() })
            .separator()
            .item("Select All", "select-all")
            .key("a")
            .enabled(definition || detail || field.is_some_and(|f| !f.text().is_empty()) || free && self.visible_page().is_some())
            .separator()
            .item("Find…", "find")
            .key("f")
            .enabled(loaded && self.mode == "browse" && self.has_part("TableFilter"))
            .item("Clear Filter", "clear-filter")
            .enabled(loaded && self.mode == "browse" && self.grid.finding);
        let row = self.selected().is_some();
        let writable = self.writable();
        let table = Menu::new("Table")
            .item("New Table…", "new-table")
            .enabled(loaded && self.can_write())
            .separator()
            .item("Add Row…", "add-row")
            .enabled(writable)
            .item("Edit Cell", "edit-cell")
            .enabled(writable && row)
            .item("Edit Row…", "edit-row")
            .enabled(writable && row)
            .item("Delete Row…", "delete-row")
            .enabled(writable && row)
            .separator()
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
            .item("Pin View", "pin-view")
            .checked(self.pinned == Some(self.mode))
            .enabled(free)
            .item("Pinned View", "pinned-view")
            .enabled(free && self.pinned.is_some_and(|mode| mode != self.mode))
            .separator()
            .item("Previous Page", "previous-page")
            .enabled(free && self.visible_page().is_some_and(|p| p.offset > 0))
            .item("Next Page", "next-page")
            .enabled(free && self.visible_page().is_some_and(|p| p.more));
        let view = view.separator().item(if self.sidebar.collapsed() { "Show Sidebar" } else { "Hide Sidebar" }, "sidebar").enabled(loaded);
        let transaction = Menu::new("Transaction")
            .item("Begin Transaction", "begin")
            .enabled(loaded && self.can_write() && !self.history.active)
            .item("Review Changes…", "review")
            .enabled(free && self.history.active)
            .separator()
            .item("Commit…", "commit")
            .enabled(free && self.can_write() && self.history.dirty() && !self.history.detached)
            .item("Roll Back…", "rollback")
            .enabled(free && self.history.active);
        olo_kit::menu::with_command_profile(vec![file, edit, view, table, self.sql_menu(cx), transaction, self.tools_menu()], "olo.databases")
    }

    fn stop(&self, cx: &mut Cx<Self>) {
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Release);
            self.logins.cancel();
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
                let key = &event.keystroke;
                if v.mode == "query" && v.sql.is_focused(cx) && !v.sql.read(cx).is_composing() && (key.modifiers.control || key.modifiers.platform) {
                    match key.key.as_str() {
                        "enter" => {
                            cx.stop_propagation();
                            v.run_sql(key.modifiers.shift, cx);
                            return;
                        }
                        "space" => {
                            cx.stop_propagation();
                            v.complete_sql(cx);
                            return;
                        }
                        _ => {}
                    }
                }
                if key.key == "escape" && v.tools.open() && !v.busy() {
                    v.hide_tools(cx);
                    cx.stop_propagation();
                } else if key.key == "escape" && v.history.showing && v.free() {
                    v.command("back-review", cx);
                    cx.stop_propagation();
                } else if key.key == "escape" && (v.job.is_some() || v.draft.is_some()) {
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
        let loading = self.job.as_ref().is_some_and(|j| j.label == "Reading database…");
        let querying = self.job.as_ref().is_some_and(|j| j.label == "Running query…");
        let copying_rows = !self.history.showing && self.job.as_ref().is_some_and(|j| j.label == "Copying…");
        // A reply can already be queued when the tab loses its permission.
        let stopped = self.job.take().is_some_and(|job| job.stop.load(Ordering::Acquire) || job.login.as_ref().is_some_and(|login| !login.live()));
        if loading && (stopped || reply.is_err()) && self.browser.is_some() {
            self.grid.restore_filter(self.grid.applied.clone(), cx);
            self.rows.state_mut().sort = self.grid.filter.sort;
        }
        match reply {
            Ok(Done::Saved(at)) => {
                self.history = history::History::default();
                self.clear_draft(cx);
                self.book.clear_results();
                if let Some(b) = self.browser.as_mut() {
                    b.page = None;
                    b.schema = None;
                    b.at = at.clone();
                }
                self.choose("browse", cx);
                self.load(at, cx);
            }
            Ok(Done::SavedSql(name)) => {
                let current = &mut self.book.editors[self.book.active];
                current.title = name;
                current.dirty = false;
                self.sql_changed = false;
                self.revision = self.revision.wrapping_add(1);
                self.focus_view(cx);
            }
            Ok(Done::Maintained(title, text)) => {
                // VACUUM can assign new row IDs. Clear all references to
                // the old rows even if the user stops the subsequent read.
                self.book.clear_results();
                self.report(title, text, cx);
                if let Some(db) = &mut self.browser {
                    db.page = None;
                    db.schema = None;
                    let at = db.at.clone();
                    self.load(at, cx);
                }
            }
            Ok(Done::Published) => self.hide_tools(cx),
            Ok(Done::Report(title, text)) => self.report(title, text, cx),
            _ if stopped => {
                self.sync_table();
                if querying {
                    self.focus_view(cx);
                }
            }
            Ok(Done::Copied(item)) => olo_kit::clipboard::write(item),
            Ok(Done::Choose(pick, title, panel)) => self.show_file(pick, title, *panel, cx),
            Ok(Done::Input(input)) => self.map_columns(Some(input), None, cx),
            Ok(Done::ReadSql(draft)) => self.add_editor(draft, cx),
            Ok(Done::Blob(blob)) => self.set_blob(blob, cx),
            Ok(Done::Links(links, follow)) => self.show_links(links, follow, cx),
            Ok(Done::Comparison(comparison)) => self.show_comparison(comparison, cx),
            Ok(Done::Panel(new, panel)) => self.show_picker(new, *panel, cx),
            Ok(Done::Query(out, paging)) => self.show_output(out, paging, cx),
            Err(e) if querying => self.sql_error(&e, cx),
            Ok(Done::Page(browser, same)) => {
                if !same {
                    self.grid.reset(cx);
                }
                self.install(browser, false, cx);
            }
            Ok(Done::Open(browser)) => self.attach(browser, None, None, cx),
            Ok(Done::Connected(browser, remote, index)) => self.attach(browser, remote, index, cx),
            Ok(Done::Staged(group)) => {
                self.hide_tools(cx);
                self.stage(group, true, cx);
            }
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
        } else if copying_rows {
            // A long copy replaced the focused grid with the progress view.
            // Give the selection its keyboard back when the grid returns.
            let model = if self.mode == "query" { &self.result_rows } else { &self.rows };
            model.focus(cx);
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.tools_command(command, cx) {
            return true;
        }
        match command {
            "new-database" => self.pick(true, cx),
            "open" => self.pick(false, cx),
            "connect" => self.connect_remote(cx),
            "disconnect" => self.disconnect(cx),
            "sidebar" => {
                self.sidebar.set_collapsed(!self.sidebar.collapsed());
                cx.invalidate();
            }
            "begin" if self.free() && self.can_write() && !self.history.active => {
                self.history.active = true;
                self.history_changed(cx);
            }
            "review" if self.free() && self.history.active => {
                self.history.showing = true;
                self.history_changed(cx);
            }
            "back-review" => {
                self.history.showing = false;
                self.focus_view(cx);
                cx.invalidate();
            }
            "copy-operation" => return self.copy_operation(cx),
            "copy" if self.history.showing && (!self.detail.is_focused(cx) || self.detail.read(cx).selected_text().is_empty()) => return self.copy_operation(cx),
            "commit" => self.finish(true, cx),
            "rollback" => self.finish(false, cx),
            "undo" | "undo-change" if self.active(cx).is_none() => self.undo_batch(false, cx),
            "redo" | "redo-change" if self.active(cx).is_none() => self.undo_batch(true, cx),
            "find" if self.free() && self.mode == "browse" && self.has_part("TableFilter") => {
                self.grid.finding = true;
                self.grid.search.focus(cx);
                cx.invalidate();
            }
            "find-table" => self.search(cx),
            "clear-filter" if self.free() => {
                self.grid.reset(cx);
                self.refresh_grid(cx);
            }
            "filter-value" => self.filter_value(cx),
            "edit-cell" => self.edit_cell(cx),
            "paste" if self.active(cx).is_none() && self.writable() => self.paste_grid(cx),
            "select-all" if self.free() && self.active(cx).is_none() && self.visible_page().is_some() => {
                let model = if self.mode == "query" { &self.result_rows } else { &self.rows };
                model.state_mut().select_all(self.visible_page().unwrap().rows.len());
                model.focus(cx);
                cx.invalidate();
            }
            "refresh" if self.free() => self.refresh_database(cx),
            "new-table" => self.new_table(cx),
            "copy" | "select-all" if self.detail.is_focused(cx) && (self.history.showing || self.tools.open()) => {
                if command == "select-all" {
                    self.detail.update(cx, TextView::select_all);
                } else {
                    let text = self.detail.read(cx).selected_text();
                    if text.is_empty() {
                        return false;
                    }
                    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text.to_owned()));
                }
            }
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
            "copy-row" => return self.copy_grid(cx),
            "copy" if self.active(cx).is_none() => return self.copy_grid(cx),
            "add-row" => self.edit(false, cx),
            "edit-row" => self.edit(true, cx),
            "delete-row" => self.delete(cx),
            "save" if self.grid.inline.is_some() => self.save_inline(cx),
            "save" if self.free() && self.mode == "query" => self.request_file(transfer::Pick::SaveSql, cx),
            "save" => self.save(cx),
            "stop" => self.stop(cx),
            "run-query" => self.run_sql(false, cx),
            "plan" => self.run_sql(true, cx),
            "new-query" => self.add_editor(notebook::Draft::default(), cx),
            "close-query" => self.close_editor(self.book.active, cx),
            "complete" => self.complete_sql(cx),
            "result-query" => self.open_result_query(cx),
            "format" if self.free() && self.mode == "query" && self.has_part("SqlEditor") => {
                let formatted = sql::formatted(self.sql.read(cx).text());
                if formatted.len() > notebook::SQL_LIMIT {
                    self.error("Use one statement of at most 32 KiB.", cx);
                } else {
                    self.sql.update(cx, |f, cx| f.replace_all(&formatted, cx));
                    self.sql.focus(cx);
                }
            }
            command if command.starts_with("sql-history-") => {
                if let Some(text) = command[12..].parse::<usize>().ok().and_then(|i| self.book.history.get(i)).cloned() {
                    self.add_editor(notebook::Draft { text, dirty: true, ..Default::default() }, cx);
                }
            }
            "pin-view" if self.free() => {
                self.pinned = (self.pinned != Some(self.mode)).then_some(self.mode);
                cx.invalidate();
            }
            "pinned-view" if self.free() => {
                if let Some(mode) = self.pinned {
                    self.choose(mode, cx);
                }
            }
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
        let approved = self.close_vote.take() == Some(self.revision);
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
        if approved || (self.resume.is_none() && self.recovery_revision(cx).is_none()) {
            return true;
        }
        cx.defer_close();
        self.confirm_discard(true, cx);
        false
    }

    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        if !shown {
            // Stop even if Passwords hasn't registered its socket yet.
            if self.job.as_ref().is_some_and(|job| job.login.is_some()) {
                self.stop(cx);
            }
            self.logins.suspend();
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.job = None;
        self.logins.clear();
    }
}

impl Workspace {
    fn confirm_discard(&mut self, close: bool, cx: &mut Cx<Self>) {
        if self.busy() {
            return;
        }
        let edit = self.history.dirty() || self.design_dirty(cx) || self.draft.is_some() || self.resume.as_ref().is_some_and(|p| p.draft.is_some());
        let message = match (edit, self.dirty_sql()) {
            (true, true) => "Discard all pending changes and unsaved queries?",
            (true, false) => "Discard all pending changes?",
            _ => "Discard all unsaved queries?",
        };
        self.closing = close;
        let revision = self.revision;
        let answer = cx.listener(move |v, choice: &Option<usize>, cx| {
            v.asking = false;
            v.closing = false;
            if close && *choice == Some(0) {
                // Another tab can still cancel. Leave the work intact
                // and approve only this revision on the next close vote.
                v.close_vote = Some(revision);
                cx.request_close();
                // Both calls run on the window looper in order. If the
                // host stops before asking us, the answer expires here.
                cx.view_ref().update(cx, |v, _| v.close_vote = None);
            } else if *choice == Some(0) {
                v.resume = None;
                v.tools.designer = None;
                v.history = history::History::default();
                v.clear_draft(cx);
                v.sql_changed = false;
                v.book = notebook::Book::default();
                v.sql.update(cx, TextField::clear_secret);
                v.suggest_sql(cx);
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
