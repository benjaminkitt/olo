use crate::{Broker, Catalog, Change, Listing, PAGE, Page, Proposal, Record, Request, Response, Review, shape_name, transfer};
use olo_kit::{
    Child, Cx, Element, IntoElement as _, Menu, MenuBar, ParentElement as _, Styled as _, View, agent, div,
    file_panel::{self, FilePanel, PanelResult},
    files, metrics as m, px,
    search::{SearchEvent, SearchField, search_field},
    style,
    widgets::{Button, Column, ColumnListView, ListModel, MenuField, SCROLL_BAR, SegmentedControl, StringView, TextControl, TextField, TextFieldEvent, Tone, alert_card_plain, text_field},
};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Screen {
    Catalog,
    Info,
    Records,
    Fields,
    History,
    Mappings,
    Edit(usize),
    Review,
}

#[derive(Clone)]
pub(crate) enum Msg {
    Command(&'static str),
    Selected,
    Open(usize),
    Sort,
    Search,
    Field(usize),
    Group(usize),
    Page(bool),
    File(PathBuf, Option<files::Identity>, bool),
    Progress(u64, u64, u64),
    Result(u64, Box<Result<Response, String>>),
}

pub(crate) struct Inspector {
    broker: Broker,
    screen: Screen,
    back: Screen,
    catalog: Catalog,
    private: bool,
    listing: Listing,
    page: Page,
    open: Option<Record>,
    review: Option<Review>,
    examples: Vec<crate::Example>,
    list: ListModel,
    rows: Vec<Vec<String>>,
    search: Child<SearchField>,
    input: Child<TextField>,
    status: String,
    error: Option<String>,
    generation: u64,
    busy: Option<Arc<AtomicBool>>,
    changes: bool,
}

impl Drop for Inspector {
    fn drop(&mut self) {
        self.stop()
    }
}

impl Inspector {
    pub(crate) fn new(broker: Broker, cx: &mut Cx<Self>) -> Self {
        let search = search_field(cx, "Search IDs and values");
        let input = text_field(cx, |field| field.name("New value"));
        cx.subscribe(&search, |_: &mut Self, event: &SearchEvent, cx| match event {
            SearchEvent::Changed => cx.send(Msg::Search),
            SearchEvent::Entered => cx.send(Msg::Command("open")),
        });
        cx.subscribe(&input, |_: &mut Self, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Entered) {
                cx.send(Msg::Command("review"))
            }
        });
        let mut view = Self {
            broker,
            screen: Screen::Catalog,
            back: Screen::Catalog,
            catalog: Catalog::default(),
            private: olo_kit::restored_state().as_deref() == Some("private"),
            listing: Listing::default(),
            page: Page::default(),
            open: None,
            review: None,
            examples: vec![],
            list: ListModel::new(false),
            rows: vec![],
            search,
            input,
            status: String::new(),
            error: None,
            generation: 0,
            busy: None,
            changes: false,
        };
        view.request(Request::Catalog, cx);
        view
    }

    fn stop(&mut self) {
        if let Some(stop) = self.busy.take() {
            stop.store(true, Ordering::Release);
        }
        self.generation += 1;
    }

    fn request(&mut self, request: Request, cx: &mut Cx<Self>) {
        self.stop();
        let generation = self.generation;
        self.changes = matches!(request, Request::Apply(_));
        self.status = if self.changes { "Saving…" } else { "Reading…" }.into();
        self.error = None;
        self.busy = Some(Arc::default());
        let broker = self.broker.clone();
        cx.work(move || broker(request).map_err(|e| e.to_string()), move |r| Msg::Result(generation, Box::new(r)));
    }

    fn records(&mut self, first: bool, cx: &mut Cx<Self>) {
        if first {
            self.listing.offset = 0;
            self.listing.sequence = None
        }
        self.request(Request::Records(self.listing.clone()), cx);
    }

    fn owner(&self, id: Option<i64>) -> String {
        match id {
            Some(id) => self.catalog.apps.get(&id).cloned().unwrap_or_else(|| format!("Removed app {id}")),
            None => "Data Kit".into(),
        }
    }

    fn kind(&self) -> Option<&otalk_store::Kind> {
        self.catalog.kinds.iter().find(|k| k.name == self.listing.kind)
    }

    fn index(&self, i: usize) -> Option<&otalk_store::Kind> {
        self.catalog.kinds.iter().filter(|k| k.private == self.private).nth(i)
    }

    fn select(&mut self, screen: Screen) {
        let previous = self.screen;
        self.screen = screen;
        self.error = None;
        self.list = ListModel::new(false);
        if screen == Screen::Records {
            self.list.state_mut().sort = self.listing.sort;
        }
        let names = |ids: &[i64]| {
            if ids.is_empty() { "None".to_string() } else { ids.iter().map(|id| self.owner(Some(*id))).collect::<Vec<_>>().join(", ") }
        };
        self.rows = match screen {
            Screen::Catalog => self
                .catalog
                .kinds
                .iter()
                .filter(|k| k.private == self.private)
                .map(|k| {
                    let name = if k.private { self.owner(k.owner) } else { k.name.clone() };
                    vec![name, style::thousands(k.count), self.owner(k.owner), names(&k.readers), names(&k.writers)]
                })
                .collect(),
            Screen::Info => {
                let Some(k) = self.kind() else { return };
                let retention = if k.private { "Only the owning app can read these values." } else { "Shared records remain here if the app is removed." };
                let mut rows = vec![vec!["Owner".into(), self.owner(k.owner)], vec!["Storage".into(), self.catalog.location.clone()], vec!["Retention".into(), retention.into()]];
                if !k.private {
                    rows.push(vec!["Readers".into(), names(&k.readers)]);
                    rows.push(vec!["Writers".into(), names(&k.writers)]);
                    for field in &k.fields {
                        rows.push(vec![field.name.clone(), shape_name(&field.shape)]);
                    }
                    for rule in &k.rules {
                        rows.push(vec!["Rule".into(), rule.clone()]);
                    }
                }
                rows
            }
            Screen::Records => self.page.rows.iter().map(|r| vec![r.key.id.clone(), r.value.clone(), r.key.revision.to_string()]).collect(),
            Screen::Fields | Screen::Edit(_) => self.open.iter().flat_map(|r| &r.fields).map(|f| vec![f.name.clone(), f.text.clone(), f.shape.clone()]).collect(),
            Screen::History => self
                .open
                .iter()
                .flat_map(|r| &r.history)
                .map(|v| vec![v.number.to_string(), v.at.clone(), self.history_app(&v.app), if v.deleted { "Deleted".into() } else { v.why.clone() }])
                .collect(),
            Screen::Mappings => self.examples.iter().map(|row| vec![row.source.clone(), row.projected.clone(), row.writes.clone(), row.app.clone()]).collect(),
            Screen::Review => self.review.iter().flat_map(|r| &r.differences).map(|d| d.to_vec()).collect(),
        };
        let selected = match screen {
            Screen::Edit(index) => index,
            Screen::Fields if matches!(previous, Screen::Edit(_)) => {
                if let Screen::Edit(i) = previous {
                    i
                } else {
                    0
                }
            }
            Screen::Records => self.open.as_ref().and_then(|r| self.page.rows.iter().position(|v| r.key.id == v.key.id)).unwrap_or(0),
            Screen::Catalog => self.catalog.kinds.iter().filter(|k| k.private == self.private).position(|k| k.name == self.listing.kind).unwrap_or(0),
            _ => 0,
        };
        if !self.rows.is_empty() {
            self.list.state_mut().select(selected.min(self.rows.len() - 1))
        }
        self.status = self.summary();
    }

    fn history_app(&self, app: &str) -> String {
        match app {
            "inspector" => "Data Inspector".into(),
            "fixture" => "Sample records".into(),
            _ => {
                if let Some(id) = app.strip_prefix("app ").and_then(|s| s.parse().ok()) {
                    self.owner(Some(id))
                } else {
                    app.to_string()
                }
            }
        }
    }

    fn summary(&self) -> String {
        match self.screen {
            Screen::Catalog => {
                if self.private {
                    "Only counts are shown".into()
                } else {
                    "Shared records stay after removing an app".into()
                }
            }
            Screen::Records if self.page.total > 0 => format!("{} to {} of {}", self.listing.offset + 1, self.listing.offset + self.rows.len(), style::thousands(self.page.total)),
            Screen::Records => "No matching records".into(),
            Screen::Info => "Storage and access".into(),
            Screen::Fields => self.open.as_ref().map_or_else(String::new, |r| format!("Revision {}", r.key.revision)),
            Screen::History => "Newest revisions first".into(),
            Screen::Mappings => "Only approved fields are shown".into(),
            Screen::Edit(i) => format!("Enter a value of type {}", self.rows[i][2]),
            Screen::Review => self.review.as_ref().map_or_else(String::new, |r| r.footer.clone()),
        }
    }

    fn preview(&mut self, change: Change, cx: &mut Cx<Self>) {
        let Some(record) = &self.open else { return };
        self.back = self.screen;
        let proposal = Proposal { key: record.key.clone(), change };
        self.request(Request::Review(proposal), cx);
    }

    fn result(&mut self, result: Result<Response, String>, cx: &mut Cx<Self>) {
        self.busy = None;
        self.changes = false;
        match result {
            Err(error) => {
                self.status.clear();
                self.error = Some(error)
            }
            Ok(Response::Catalog(catalog)) => {
                self.catalog = catalog;
                self.select(Screen::Catalog);
            }
            Ok(Response::Records(page)) => {
                self.listing.sequence = Some(page.sequence);
                self.page = page;
                self.select(Screen::Records);
            }
            Ok(Response::Open(record)) => {
                self.open = Some(record);
                self.select(Screen::Fields);
            }
            Ok(Response::Mappings(examples)) => {
                self.examples = examples;
                self.select(Screen::Mappings);
            }
            Ok(Response::Review(review)) => {
                self.review = Some(review);
                self.select(Screen::Review);
            }
            Ok(Response::Restored(_)) => self.request(Request::Catalog, cx),
            Ok(Response::Done(text)) => {
                if self.screen == Screen::Review {
                    self.select(Screen::Records);
                    self.review = None;
                    self.records(true, cx)
                } else {
                    self.status = text;
                }
            }
            _ => self.error = Some("Unexpected reply from the profile owner.".into()),
        }
    }

    fn navigate(&mut self, row: usize, info: bool, cx: &mut Cx<Self>) {
        match self.screen {
            Screen::Catalog => {
                let Some(k) = self.index(row) else { return };
                self.listing = Listing { kind: k.name.clone(), field: k.fields.first().map(|f| f.name.clone()).unwrap_or_default(), ..Listing::default() };
                self.open = None;
                self.search.update(cx, |s, cx| s.set_text("", cx));
                if self.private || info { self.select(Screen::Info) } else { self.records(true, cx) }
            }
            Screen::Records => {
                if let Some(r) = self.page.rows.get(row) {
                    self.request(Request::Open(r.key.clone()), cx)
                }
            }
            Screen::Fields => {
                if self.open.as_ref().is_some_and(|r| r.deleted) {
                    self.show_history();
                    return;
                }
                let Some(field) = self.open.as_ref().and_then(|r| r.fields.get(row)).filter(|f| f.editable) else { return };
                let text = field.text.clone();
                self.input.update(cx, move |field, cx| {
                    field.set_text(text, cx);
                    field.select_all_text(cx)
                });
                self.input.focus(cx);
                self.select(Screen::Edit(row));
            }
            Screen::History => {
                let Some(r) = &self.open else { return };
                if let Some(v) = r.history.get(row).filter(|v| !v.deleted && v.number != r.key.revision) {
                    self.preview(Change::Restore(v.number), cx)
                }
            }
            _ => (),
        }
    }

    fn show_history(&mut self) {
        self.select(Screen::History);
    }

    fn go_back(&mut self, cx: &mut Cx<Self>) {
        match self.screen {
            Screen::Catalog => {}
            Screen::Records | Screen::Info => self.request(Request::Catalog, cx),
            Screen::Fields => self.records(true, cx),
            Screen::Mappings => {
                self.examples.clear();
                self.select(Screen::Fields);
            }
            Screen::History | Screen::Edit(_) => self.select(Screen::Fields),
            Screen::Review => self.select(self.back),
        }
    }

    fn panel(&mut self, upload: bool, cx: &mut Cx<Self>) {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into());
        let (title, panel) = if upload {
            ("Restore Records", FilePanel::open(home).message("Add the records in this file. Existing record IDs cannot be replaced."))
        } else {
            (
                "Export Records",
                FilePanel::save(home, "otalk-records.json")
                    .message("Export current shared records and inline attachments. Private values, grants and history stay here. Linked files and remote records stay with their original providers."),
            )
        };
        let to = cx.messenger();
        file_panel::show(title, panel, move |answer| {
            if let PanelResult::Chosen(path) = answer.result {
                to.send(Msg::File(path, answer.replacing, upload));
            }
        });
    }

    fn transfer(&mut self, path: PathBuf, replacing: Option<files::Identity>, upload: bool, cx: &mut Cx<Self>) {
        self.stop();
        let generation = self.generation;
        let broker = self.broker.clone();
        let flag = Arc::new(AtomicBool::new(false));
        self.busy = Some(flag.clone());
        self.status = if upload { "Reading export…" } else { "Preparing export…" }.into();
        let to = cx.messenger();
        cx.work(
            move || {
                transfer::copy(&*broker, &path, replacing, upload, &flag, |n, total| {
                    to.send(Msg::Progress(generation, n, total));
                })
                .map_err(|e| e.to_string())
            },
            move |result| Msg::Result(generation, Box::new(result)),
        );
    }
}

impl Inspector {
    fn build_header(&self, width: f32, cx: &mut Cx<Self>) -> Element {
        let mut header = div().flex().flex_row().flex_shrink_0().items_center().gap(px(m::SPACING));
        let free = self.busy.is_none();
        if self.screen == Screen::Catalog {
            let switch = SegmentedControl::new("storage", ["Shared", "App-private"], usize::from(self.private)).enabled(free).on_choose(cx.msg_with(|n: &usize| Msg::Group(*n)));
            header = header.child(switch).child(div().flex_1().min_w_0());
            if width >= 560.0 && !self.private {
                header = header
                    .child(Button::new("Restore…").enabled(free).on_click(cx.msg(Msg::Command("restore"))))
                    .child(Button::new("Export…").enabled(free && !self.private).on_click(cx.msg(Msg::Command("export"))));
            }
            return header.into_element();
        }
        let back = if matches!(self.screen, Screen::Edit(_) | Screen::Review) { "Cancel" } else { "Back" };
        header = header.child(Button::new(back).enabled(free).on_click(cx.msg(Msg::Command("back"))));
        let title = match self.screen {
            Screen::Info => self.kind().map_or_else(String::new, |k| if k.private { self.owner(k.owner) } else { k.name.clone() }),
            Screen::Records => self.listing.kind.clone(),
            Screen::Fields | Screen::History => self.open.as_ref().map(|r| format!("{}  /  {}", r.key.kind, r.key.id)).unwrap_or_default(),
            Screen::Mappings => format!("{} mappings", self.listing.kind),
            Screen::Edit(i) => format!("Edit {}", self.rows[i][0]),
            Screen::Review => self.review.as_ref().unwrap().title.clone(),
            Screen::Catalog => unreachable!(),
        };
        if self.screen == Screen::Records {
            let field_names = self.kind().into_iter().flat_map(|k| &k.fields).map(|f| f.name.clone()).collect::<Vec<_>>();
            let selected = field_names.iter().position(|s| s == &self.listing.field).unwrap_or_default();
            let field = MenuField::new("fields", field_names.into_iter().map(Into::into).collect(), selected).name("Field").on_change(cx.msg_with(|i: &usize| Msg::Field(*i)));
            let field_width = field.natural_width().clamp(96.0, (width * 0.32).max(96.0));
            let field = field.width(field_width);
            if width >= 540.0 {
                let natural = f32::from(style::text_width(title.clone(), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::BOLD))).ceil() + 2.0;
                header = header.child(div().w(px(natural.min(width * 0.22))).flex_shrink_0().child(StringView::new(title).bold(true).cut(true)))
            }
            return header.child(field).child(div().flex_1().min_w_0().child(&self.search)).into_element();
        }
        header = header.child(div().flex_1().min_w_0().child(StringView::new(title).bold(true).cut(true)));
        if self.screen == Screen::Fields {
            if width >= 440.0 && self.open.as_ref().is_some_and(|r| !r.deleted) {
                header = header.child(Button::new("Mappings").enabled(free).on_click(cx.msg(Msg::Command("mappings"))));
            }
            header = header.child(Button::new("History").enabled(free).on_click(cx.msg(Msg::Command("history"))));
        }
        header.into_element()
    }

    fn columns(&self, width: f32) -> Vec<Column> {
        let room = (width - SCROLL_BAR - 4.0).max(280.0);
        let narrow = room < 470.0;
        match self.screen {
            Screen::Catalog if self.private => vec![Column::new("App", room - 100.0), Column::new("Values", 100.0).right()],
            Screen::Catalog => {
                let w = (room - 80.0) / if room >= 570.0 { 4.0 } else { 2.0 };
                let mut columns = vec![Column::new("Kind", w), Column::new("Records", 80.0).right(), Column::new("Owner", w)];
                if room >= 570.0 {
                    columns.extend([Column::new("Readers", w), Column::new("Writers", w)])
                }
                columns
            }
            Screen::Info => vec![Column::new("Property", room.min(500.0) * 0.33), Column::new("Details", room - room.min(500.0) * 0.33)],
            Screen::Records => {
                let id = (room * 0.32).min(230.0);
                vec![Column::new("ID", id), Column::new(self.listing.field.clone(), room - id - 80.0), Column::new("Revision", 80.0).right()]
            }
            Screen::Fields | Screen::Edit(_) => {
                let name = (room * 0.30).min(160.0);
                let mut cols = vec![Column::new("Field", name), Column::new("Value", room - name - if narrow { 0.0 } else { 152.0 })];
                if !narrow {
                    cols.push(Column::new("Type", 152.0))
                }
                cols
            }
            Screen::History => {
                let mut cols = vec![Column::new("Revision", 76.0).right(), Column::new("When", 155.0), Column::new("App", if narrow { room - 231.0 } else { 120.0 })];
                if !narrow {
                    cols.push(Column::new("Reason", room - 351.0))
                }
                cols
            }
            Screen::Mappings => {
                let writes = if narrow { 90.0 } else { 115.0 };
                let app = if room >= 625.0 { 110.0 } else { 0.0 };
                let column = (room - writes - app) / 2.0;
                let mut columns = vec![Column::new("Stored value", column), Column::new("App value", column), Column::new("Changes", writes)];
                if app > 0.0 {
                    columns.push(Column::new("App", app));
                }
                columns
            }
            Screen::Review => {
                let name = (room * 0.25).min(160.0);
                let value = (room - name) / 2.0;
                let blocked = self.review.as_ref().is_some_and(|r| r.blocked);
                vec![Column::new("Field", name), Column::new(if blocked { "Selected edit" } else { "Before" }, value), Column::new(if blocked { "Newer edit" } else { "After" }, value)]
            }
        }
    }

    fn list(&self, width: f32, cx: &mut Cx<Self>) -> Element {
        let sorting = self.screen == Screen::Records;
        let columns = self.columns(width).into_iter().map(|c| if sorting { c } else { c.no_sort() }).collect::<Vec<_>>();
        let empty = if self.busy.is_some() {
            "Reading…"
        } else {
            match self.screen {
                Screen::Catalog if self.private => "No apps have saved private values.",
                Screen::Catalog => "Open an otalk app to register its record types.",
                Screen::Records if self.listing.deleted => "There are no deleted records.",
                Screen::Records if !self.listing.query.is_empty() => "No records match the search.",
                Screen::Records => "There are no records yet.",
                Screen::Mappings => "No other app can read this record through a mapping.",
                _ => "No fields",
            }
        };
        let mut view = ColumnListView::new(cx, format!("inspector-{:?}", self.screen), &self.list, columns, self.rows.len(), |v: &Self, cell, g| {
            if let Some(text) = v.rows.get(cell.row).and_then(|r| r.get(cell.column)) {
                cell.text(g, text.clone());
            }
        })
        .row_key(|v: &Self, row| style::key(v.rows.get(row)))
        .empty_text(empty)
        .on_select(cx.msg(Msg::Selected))
        .on_open(cx.msg_with(|i: &usize| Msg::Open(*i)));
        if sorting {
            view = view.on_sort(cx.msg(Msg::Sort));
        }
        div().flex_1().min_h_0().flex().flex_col().child(view).into_element()
    }

    fn footer(&self, width: f32, cx: &mut Cx<Self>) -> Element {
        let mut row = div().flex().flex_row().items_center().flex_shrink_0().gap(px(m::TIGHT));
        let selected = self.list.selected_row();
        let text = if self.screen == Screen::Catalog && !self.private && self.busy.is_none() && width < 480.0 && self.error.is_none() { "Shared records".to_string() } else { self.status.clone() };
        let status = StringView::new(text).dim(true).cut_words(true);
        row = row.child(div().flex_1().min_w_0().child(status));
        if self.busy.is_some() {
            if !self.changes {
                row = row.child(Button::new("Stop").on_click(cx.msg(Msg::Command("stop"))))
            }
            return row.into_element();
        }
        let button = |label: &'static str, command: &'static str, enabled: bool, primary: bool| Button::new(label).enabled(enabled).default(primary).on_click(cx.msg(Msg::Command(command)));
        if self.error.is_some() {
            return row.child(button("Dismiss", "dismiss", true, true)).into_element();
        }
        match self.screen {
            Screen::Catalog => {
                if !self.private {
                    row = row.child(button("Info", "info", selected.is_some(), false));
                }
                row = row.child(button(if self.private { "Info" } else { "Open" }, "open", selected.is_some(), true));
            }
            Screen::Info => {
                if !self.private {
                    row = row.child(button("Records", "records", true, true))
                }
            }
            Screen::Records => {
                if self.page.total > PAGE {
                    row = row
                        .child(Button::new("Previous").enabled(self.listing.offset > 0).on_click(cx.msg(Msg::Page(false))))
                        .child(Button::new("Next").enabled(self.listing.offset + PAGE < self.page.total).on_click(cx.msg(Msg::Page(true))));
                }
                if self.page.total <= PAGE || width >= 550.0 {
                    row = row.child(button(if self.listing.deleted { "Current" } else { "Deleted" }, "deleted", true, false));
                }
                row = row.child(button("Open", "open", selected.is_some(), true));
            }
            Screen::Fields => {
                let r = self.open.as_ref().unwrap();
                if r.deleted {
                    row = row.child(button("Remove Permanently…", "purge", true, false)).child(button("Restore…", "restore-row", true, true));
                } else {
                    let editable = selected.and_then(|i| r.fields.get(i)).is_some_and(|f| f.editable);
                    row = row.child(button("Delete…", "delete", true, false)).child(button("Edit…", "open", editable, true));
                }
            }
            Screen::History => {
                let r = self.open.as_ref().unwrap();
                let allowed = selected.and_then(|i| r.history.get(i)).is_some_and(|v| !v.deleted && r.key.revision != v.number);
                row = row.child(button("Undo Change…", "undo-record", selected.is_some(), false)).child(button("Restore…", "open", allowed, true));
            }
            Screen::Mappings => (),
            Screen::Edit(_) => row = row.child(button("Review…", "review", true, true)),
            Screen::Review => {
                let action = &self.review.as_ref().unwrap().proposal.change;
                let label = match action {
                    Change::Set { .. } => "Save",
                    Change::Delete => "Delete",
                    Change::Purge => "Remove Permanently",
                    Change::Restore(_) => "Restore",
                    Change::Undo(_) => "Undo",
                };
                let blocked = self.review.as_ref().is_some_and(|r| r.blocked);
                row = row.child(button(label, "apply", !blocked, !matches!(action, Change::Delete | Change::Purge | Change::Undo(_))));
            }
        }
        row.into_element()
    }
}

impl View for Inspector {
    type Message = Msg;
    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Command(command) => {
                self.command(command, cx);
            }
            Msg::Selected => {}
            Msg::Open(row) if self.busy.is_none() => self.navigate(row, false, cx),
            Msg::Sort => {
                self.listing.sort = self.list.state().sort;
                self.records(true, cx)
            }
            Msg::Search if self.screen == Screen::Records => {
                self.listing.query = self.search.read(cx).text(cx).to_owned();
                self.records(true, cx)
            }
            Msg::Field(index) => {
                if let Some(f) = self.kind().and_then(|k| k.fields.get(index)) {
                    self.listing.field = f.name.clone();
                    self.records(true, cx);
                }
            }
            Msg::Group(index) => {
                self.private = index == 1;
                self.select(Screen::Catalog);
            }
            Msg::Page(forward) => {
                self.listing.offset = if forward { self.listing.offset + PAGE } else { self.listing.offset.saturating_sub(PAGE) };
                self.records(false, cx)
            }
            Msg::File(path, replacing, upload) => self.transfer(path, replacing, upload, cx),
            Msg::Progress(n, done, total) if n == self.generation => self.status = format!("{} of {} bytes", style::integer(done), style::integer(total)),
            Msg::Result(n, result) if n == self.generation => self.result(*result, cx),
            _ => return,
        }
        cx.invalidate()
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.busy.is_some() && !matches!(command, "stop" | "close" | "quit") {
            return false;
        }
        match command {
            "close" => cx.close_window(),
            "quit" => olo_kit::quit(),
            "stop" if !self.changes => {
                self.stop();
                self.status = "Stopped".into();
            }
            "dismiss" => {
                self.error = None;
                self.status = self.summary();
            }
            "back" => self.go_back(cx),
            "refresh" if self.screen == Screen::Catalog => self.request(Request::Catalog, cx),
            "refresh" if self.screen == Screen::Records => self.records(true, cx),
            "find" if self.screen == Screen::Records => self.search.update(cx, |s, cx| s.focus(cx)),
            "open" | "info" => {
                if let Some(row) = self.list.selected_row() {
                    self.navigate(row, command == "info", cx)
                }
            }
            "records" if self.screen == Screen::Info && !self.private => self.records(true, cx),
            "deleted" if self.screen == Screen::Records => {
                self.listing.deleted = !self.listing.deleted;
                self.records(true, cx)
            }
            "history" if self.screen == Screen::Fields => self.show_history(),
            "mappings" if self.screen == Screen::Fields => {
                if let Some(record) = self.open.as_ref().filter(|r| !r.deleted) {
                    self.request(Request::Mappings(record.key.clone()), cx);
                }
            }
            "undo-record" if self.screen == Screen::History => {
                if let Some(version) = self.list.selected_row().and_then(|i| self.open.as_ref()?.history.get(i)) {
                    self.preview(Change::Undo(version.number), cx);
                }
            }
            "delete" if self.screen == Screen::Fields => self.preview(Change::Delete, cx),
            "purge" if self.screen == Screen::Fields => self.preview(Change::Purge, cx),
            "restore-row" if self.screen == Screen::Fields => {
                if let Some(previous) = self.open.as_ref().and_then(|r| r.history.iter().find(|v| !v.deleted)) {
                    self.preview(Change::Restore(previous.number), cx);
                }
            }
            "review" => {
                if let Screen::Edit(index) = self.screen {
                    let field = self.rows[index][0].clone();
                    let text = self.input.read(cx).text().to_string();
                    self.preview(Change::Set { field, text }, cx);
                }
            }
            "apply" if self.screen == Screen::Review => {
                if let Some(review) = &self.review
                    && !review.blocked
                {
                    self.request(Request::Apply(review.clone()), cx)
                }
            }
            "export" | "restore" if self.screen == Screen::Catalog && !self.private => self.panel(command == "restore", cx),
            _ => return false,
        }
        cx.invalidate();
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        agent::protect(cx, !matches!(self.screen, Screen::Catalog | Screen::Info));
        let bar = MenuBar::of(self, cx, |v, _| {
            let free = v.busy.is_none();
            let catalog = v.screen == Screen::Catalog && free;
            let records = v.screen == Screen::Records && free;
            vec![
                Menu::new("File").app_items(None).item("Export Records…", "export").enabled(catalog && !v.private).item("Restore Records…", "restore").enabled(catalog && !v.private).close_quit(),
                Menu::new("Edit").item("Find…", "find").key("f").enabled(records),
                Menu::new("View")
                    .item("Back", "back")
                    .key("[")
                    .enabled(free && v.screen != Screen::Catalog)
                    .item("Refresh", "refresh")
                    .key("r")
                    .enabled(catalog || records)
                    .item(if v.listing.deleted { "Current Records" } else { "Deleted Records" }, "deleted")
                    .enabled(records)
                    .item("Mappings", "mappings")
                    .enabled(v.screen == Screen::Fields && v.open.as_ref().is_some_and(|r| !r.deleted) && free)
                    .item("History", "history")
                    .enabled(v.screen == Screen::Fields && free),
            ]
        });
        let size = cx.viewport_size();
        let short = f32::from(size.height) < 310.0;
        let inset = m::WINDOW_INSET;
        let width = f32::from(size.width) - inset * 2.0;
        let spacing = if short { m::TIGHT } else { m::SPACING };
        let mut body = div().flex().flex_1().min_h_0().flex_col().p(px(inset)).gap(px(spacing)).child(self.build_header(width, cx));
        if let Some(error) = &self.error {
            let title = match self.screen {
                Screen::Edit(_) => "Check the new value",
                Screen::Review => "The change wasn’t saved",
                _ => "The records couldn’t be opened",
            };
            body = body.child(alert_card_plain(Tone::Failure, title, error.clone())).child(div().flex_1());
        } else if let Screen::Review = self.screen {
            let review = self.review.as_ref().unwrap();
            let destructive = matches!(review.proposal.change, Change::Delete | Change::Purge);
            if destructive {
                body = body.child(alert_card_plain(Tone::Warning, review.proposal.key.id.clone(), review.message.clone()));
            } else {
                body = body.child(StringView::new(review.message.clone()).cut(true));
            }
            if review.differences.is_empty() || short && destructive { body = body.child(div().flex_1()) } else { body = body.child(self.list(width, cx)) }
        } else {
            body = body.child(self.list(width, cx));
            if matches!(self.screen, Screen::Edit(_)) {
                body = body.child(TextControl::new(cx, &self.input).label("New value:"))
            }
        }
        div().size_full().flex().flex_col().child(bar).child(body.child(self.footer(width, cx)))
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        Some(if self.private { "private" } else { "shared" }.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handle;
    use olo_kit::{
        WindowHandle, WindowOptions,
        lint::{self, Lint},
    };
    use otalk_store::{Edit, Parts, Store, Who};
    use serde_json::json;

    const CODE: &str = r#"app Notes {
        needs Memo read because "Look up saved notes."
        view { for m in Memo.all() { Text(m.title) } }
    }
    kind Memo {
        title: Text
        must title.trim() != "" because "Enter a title."
    }"#;

    fn fixture() -> (tempfile::TempDir, Store) {
        let folder = tempfile::tempdir_in("/var/tmp").unwrap();
        let store = Store::open(folder.path()).unwrap();
        store.bind("notes", Parts { title: "Notes".into(), code: CODE.into(), ..Default::default() }, 0).unwrap();
        store.edit(&[Edit::Add { kind: "Memo".into(), id: "first".into(), body: json!({"title":"Morning tide"}) }], &Who::default()).unwrap();
        (folder, store)
    }

    fn settled(window: &WindowHandle<Inspector>) {
        lint::until_drawn(window, "the record worker", |v, _| v.busy.is_none());
        let error = lint::drawn(window, |cx| cx.update_main_view(|v: &mut Inspector, _| v.error.clone()).unwrap());
        assert!(error.is_none(), "{error:?}");
    }

    fn command(window: &WindowHandle<Inspector>, name: &'static str) {
        lint::drawn(window, move |cx| cx.update_main_view(|v: &mut Inspector, cx| assert!(v.command(name, cx))).unwrap());
        settled(window);
    }

    #[test]
    fn review_keeps_edits_private_and_cancel_leaves_the_record_alone() {
        let _lint = Lint::new();
        let (_dir, store) = fixture();
        let live = store.clone();
        let window = olo_kit::open_window(WindowOptions::new("Data Inspector", 520.0, 345.0), move |cx| Inspector::new(Arc::new(move |request| handle(request, &live)), cx));
        settled(&window);
        assert!(!lint::nodes(&window).is_empty());
        for _ in 0..3 {
            command(&window, "open")
        }
        assert!(lint::nodes(&window).is_empty());
        lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Inspector, cx| v.input.update(cx, |f, cx| f.set_text("Evening tide", cx))).unwrap());
        command(&window, "review");
        assert!(lint::nodes(&window).is_empty());
        command(&window, "back");
        assert_eq!(store.get("Memo", "first").unwrap().unwrap()["title"], "Morning tide");
        command(&window, "review");
        command(&window, "apply");
        assert_eq!(store.get("Memo", "first").unwrap().unwrap()["title"], "Evening tide");
        command(&window, "open");
        command(&window, "delete");
        command(&window, "apply");
        assert!(store.get("Memo", "first").unwrap().is_none());
        command(&window, "deleted");
        command(&window, "open");
        command(&window, "restore-row");
        command(&window, "apply");
        assert_eq!(store.get("Memo", "first").unwrap().unwrap()["title"], "Evening tide");
        window.close();
    }

    #[test]
    fn overview_and_edit_controls_fit_a_vertical_or_horizontal_third() {
        let mut lint = Lint::new();
        let (_dir, store) = fixture();
        let Response::Catalog(catalog) = handle(Request::Catalog, &store).unwrap() else { unreachable!() };
        let key = crate::Key { kind: "Memo".into(), id: "first".into(), revision: store.revision("Memo", "first").unwrap() };
        let Response::Open(record) = handle(Request::Open(key), &store).unwrap() else { unreachable!() };
        for (w, h, screen) in [(410.0, 760.0, Screen::Catalog), (1240.0, 221.0, Screen::Edit(0)), (410.0, 221.0, Screen::Fields)] {
            let (catalog, record) = (catalog.clone(), record.clone());
            let live = store.clone();
            let found = lint.window(&WindowOptions::new("Data Inspector", w, h), move |cx| {
                let db = live.clone();
                let mut view = Inspector::new(Arc::new(move |req| handle(req, &db)), cx);
                view.stop();
                view.catalog = catalog.clone();
                view.open = Some(record.clone());
                view.listing.kind = record.key.kind.clone();
                view.select(screen);
                view
            });
            lint::assert_clean("Data Inspector", &found);
        }
    }
}
