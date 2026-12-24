//! Helm shows only the summaries a host has sent. Project owns terminal
//! input, Activity marks and the foreground visit.
use super::*;
use olo_armada_proto::helm::{Project, Reason, Target};
use olo_kit::widgets::SegmentedControl;

#[path = "helm_watch.rs"]
mod watch;
pub(super) use watch::{Book, Watch};
#[path = "helm_tiles_view.rs"]
mod grid;
#[path = "helm_leads.rs"]
mod leads;
#[path = "helm_stream.rs"]
pub(super) mod stream;
#[path = "helm_table.rs"]
mod table;
#[path = "helm_tiles.rs"]
mod tiles;
pub(crate) use leads::Picks;

#[path = "helm_history.rs"]
mod history;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Page {
    #[default]
    Overview,
    Needs,
    History,
}

#[derive(Clone)]
pub(super) enum Message {
    Page(Page),
    Sidebar(bool),
    NewProject,
    History(history::Message),
    Switch(bool),
    Tiles(bool),
    Leads(leads::Choice),
    ClearFilters,
    Frames(u64),
    Received(String, u64),
    Search,
    Host(Option<String>),
    Needs(bool),
    Active(bool),
    Fold,
    Open(Key),
}

// What the person pressed, without any of the text a project sent.
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Key {
    pub host: String,
    pub tree: String,
    pub link: Link,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Link {
    Project(Option<String>),
    Request(Target),
    Run(String),
    Signing(String),
    Reconnect,
    Update,
    // v16 could save a host heading as a table position or navigation source.
    #[serde(alias = "Group")]
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct ViewState {
    host: Option<String>,
    query: String,
    needs: bool,
    active_only: bool,
    folded: bool,
    #[serde(default)]
    page: Page,
    #[serde(default)]
    history: history::Position,
    projects: table::Position,
    requests: table::Position,
    search_focus: bool,
    #[serde(default)]
    tiles: bool,
    #[serde(default)]
    position: tiles::Position,
}

pub(super) struct Helm {
    pub active: bool,
    pub search: Child<olo_kit::search::SearchField>,
    view: ViewState,
    table: table::Table,
    pub(super) sidebar: bool,
    history: history::History,
    pub(super) deck: tiles::Deck,
    picker: leads::Picker,
    /// Cached tile metrics keyed by `(scale.to_bits(), font_size.to_bits())` so
    /// high-frequency `Message::Frames` repaints skip repeated font measurement.
    pub(super) tile_metrics: Option<(u32, u32, olo_rex_term::terminal_pane::Metrics)>,
}

impl Helm {
    pub fn new(tiles: bool, active_only: bool, cx: &mut Cx<ArmadaApp>) -> Self {
        let search = olo_kit::search::search_field(cx, "Filter projects or agents…");
        cx.subscribe(&search, |app, ev: &olo_kit::search::SearchEvent, cx| {
            if let olo_kit::search::SearchEvent::Changed = ev {
                app.helm_message(Message::Search, cx);
            } else if matches!(ev, olo_kit::search::SearchEvent::Entered) {
                app.helm_message(Message::Sidebar(false), cx);
            }
        });
        Self {
            active: false,
            search,
            history: Default::default(),
            sidebar: false,
            table: Default::default(),
            deck: Default::default(),
            picker: Default::default(),
            tile_metrics: None,
            view: ViewState { tiles, active_only, ..Default::default() },
        }
    }

    pub fn check_host(&mut self, hosts: &[HostEntry]) {
        self.view.host = self.view.host.take().filter(|id| hosts.iter().any(|h| h.id == *id));
    }

    pub fn scoped_host(&self) -> Option<&String> {
        self.view.host.as_ref().filter(|_| self.active)
    }

    pub fn prune(&mut self, connections: &connections::Connections) {
        self.history.prune(connections);
    }

    pub fn saved(&self, cx: &Cx<ArmadaApp>) -> ViewState {
        let mut state = self.view.clone();
        self.table.save(&mut state, cx);
        state.history = self.history.save(cx);
        state.position = self.deck.position(cx);
        state.search_focus = self.search.read(cx).is_focused(cx);
        state
    }

    pub fn restore(&mut self, state: ViewState, hosts: &[HostEntry], cx: &mut Cx<ArmadaApp>) {
        self.active = true;
        self.picker.close();
        self.search.update(cx, |f, cx| {
            f.set_text(state.query.clone(), cx);
            if state.search_focus {
                f.focus(cx);
            }
        });
        self.table.restore(&state, cx);
        self.sidebar = false;
        self.history.restore(state.history.clone(), cx);
        self.deck.restore(state.position.clone());
        self.view = state;
        self.check_host(hosts);
        cx.invalidate();
    }
}

impl ArmadaApp {
    pub(super) fn helm_message(&mut self, msg: Message, cx: &mut Cx<Self>) {
        if let Message::Frames(id) = msg {
            if self.active_tiles() && self.helm.deck.received(id) {
                cx.invalidate();
            }
            return;
        }
        if !matches!(msg, Message::Received(..) | Message::Switch(_) | Message::History(_)) {
            self.helm.table.cancel_restore();
        }
        match msg {
            Message::History(message) => return self.history_message(message, cx),
            Message::Received(id, generation) => {
                let picker_before = (!self.helm.active).then(|| self.location_picker_fingerprint());
                if let Some(changed) = self.connections.take_helm(&id, generation) {
                    if changed {
                        self.sync_previews(&id, cx);
                    }
                    self.helm.prune(&self.connections);
                    if let Some((book, _)) = self.connections.helm(&id)
                        && book.live
                        && !book.host.reading
                        && self.config.helm_leads.prune(&id, &book.projects)
                    {
                        self.keep_settings(cx);
                    }
                    if self.helm.active || picker_before != Some(self.location_picker_fingerprint()) {
                        cx.invalidate();
                    }
                }
                return;
            }
            Message::Switch(on) => return self.switch_helm(on, cx),
            _ if !self.helm.active => return,
            Message::Frames(_) => return,
            Message::Leads(choice) => return self.choose_leads(choice, cx),
            Message::ClearFilters => {
                self.helm.search.update(cx, |s, cx| s.set_text(String::new(), cx));
                self.helm.view.query.clear();
                self.helm.view.needs = false;
                self.helm.view.active_only = false;
                self.config.helm_active_only = false;
                self.keep_settings(cx);
            }
            Message::Sidebar(on) => self.helm.sidebar = on,
            Message::NewProject => return self.new_project_here(cx),
            Message::Page(page) => {
                self.helm.sidebar = false;
                self.helm.view.page = page;
                if !self.active_tiles() {
                    self.helm.deck.hide(cx);
                }
            }
            Message::Tiles(tiles) => {
                self.helm.view.tiles = tiles;
                self.config.helm_tiles = tiles;
                self.keep_settings(cx);
                if !tiles {
                    self.helm.deck.hide(cx);
                }
            }
            Message::Fold => self.helm.view.folded = !self.helm.view.folded,
            Message::Search => self.helm.view.query = self.helm.search.read(cx).text(cx).to_owned(),
            Message::Needs(on) => self.helm.view.needs = on,
            Message::Active(on) => {
                self.helm.view.active_only = on;
                self.config.helm_active_only = on;
                self.keep_settings(cx);
            }
            Message::Host(id) => {
                self.helm.view.host = id;
                self.helm.check_host(&self.config.hosts);
                self.helm.sidebar = false;
            }
            Message::Open(key) => {
                self.navigation.cancel_visit();
                match &key.link {
                    Link::Reconnect => self.retry_helm(&key.host, cx),
                    Link::Update => {
                        let Some(host) = self.config.hosts.iter().find(|h| h.id == key.host).cloned() else { return };
                        let to = cx.messenger();
                        HostSetupWizard::open_for(
                            host,
                            self.config.user.clone(),
                            self.settings_unread.is_some(),
                            Arc::new(move |h, u| {
                                to.send(Msg::HostSaved(h, u));
                            }),
                        );
                    }
                    Link::Unavailable => return,
                    _ => return self.jump_from_helm(key, cx),
                }
            }
        }
        self.navigation.cancel_visit();
        cx.invalidate();
    }

    fn active_tiles(&self) -> bool {
        self.helm.active && self.helm.view.page == Page::Overview && self.helm.view.tiles
    }

    pub(super) fn still_in_helm(&self, key: &Key) -> bool {
        let Some((book, _)) = self.connections.helm(&key.host) else { return false };
        let Some(row) = book.projects.iter().find(|p| p.tree == key.tree && book.live) else { return false };
        match &key.link {
            Link::Project(lead) => row.lead.as_ref().map(|l| &l.id) == lead.as_ref(),
            Link::Run(_) => true,
            Link::Signing(id) => self.signing.project(&key.host, &key.tree).any(|q| q.id == *id),
            Link::Request(target) => row.requests.iter().any(|r| &r.target == target),
            _ => false,
        }
    }
}

const SIDEBAR_THRESHOLD: f32 = 850.;
const PAGES: [(&str, &str, Page); 3] = [("Overview", "helm", Page::Overview), ("Needs You", "requests", Page::Needs), ("Job History", "history", Page::History)];
const COMMANDS: [&str; 5] = ["helm.overview", "helm.needs", "helm.history", "helm.table", "helm.tiles"];

impl ArmadaApp {
    fn helm_selection(&self, cx: &Cx<Self>) -> Option<(Key, &'static str)> {
        if self.helm.sidebar && f32::from(cx.viewport_size().width) < SIDEBAR_THRESHOLD {
            return None;
        }
        let page = self.helm.view.page;
        let (key, label) = if page == Page::History {
            (self.helm.history.open_key()?, "Open Job")
        } else if self.active_tiles() {
            (self.helm.deck.position(cx).focused?, "Open Agent")
        } else {
            let (key, label) = self.helm.table.selection(page, cx)?;
            (key.clone(), label)
        };
        // Reconnect and Update have their own controls.
        self.still_in_helm(&key).then_some((key, label))
    }

    pub(super) fn helm_open(&mut self, review: bool, cx: &mut Cx<Self>) {
        if let Some((key, _)) = self.helm_selection(cx)
            && (!review || matches!(key.link, Link::Request(_) | Link::Signing(_)))
        {
            self.helm_message(Message::Open(key), cx);
        } else if review {
            self.helm_message(Message::Page(Page::Needs), cx);
        }
    }

    fn maintenance(&self, cx: &Cx<Self>) -> Option<Key> {
        let view = &self.helm.view;
        if view.page == Page::History || self.active_tiles() {
            return None;
        }
        let (key, _) = self.helm.table.selection(view.page, cx)?;
        matches!(key.link, Link::Reconnect | Link::Update).then(|| key.clone())
    }

    fn helm_controls(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let page = self.helm.view.page;
        let tiles = self.active_tiles();
        let history = &self.helm.history;
        let message = match command {
            "filter.options" if page == Page::Overview => {
                self.helm_message(Message::Sidebar(true), cx);
                self.helm.table.first_filter.focus(cx);
                return true;
            }
            "filter.clear" => Message::ClearFilters,
            "filter.active" => Message::Active(!self.helm.view.active_only),
            "filter.requests" => Message::Needs(!self.helm.view.needs),
            "helm.fold" if page == Page::Overview && !tiles && self.helm.table.has_requests => self.helm.table.toggle(),
            "helm.leads" if tiles => Message::Leads(leads::Choice::Open),
            "helm.reconnect" | "helm.update" => {
                let Some(key) = self.maintenance(cx) else { return true };
                if (command == "helm.update") != (key.link == Link::Update) {
                    return true;
                }
                Message::Open(key)
            }
            "helm.runs" if page == Page::History => {
                let Some((_, item)) = history.group() else { return true };
                Message::History(history::Message::Open(item.clone()))
            }
            "helm.retry" if page == Page::History && history.retry => Message::History(history::Message::Retry),
            "helm.earlier" if page == Page::History && history.earlier => Message::History(history::Message::Earlier),
            "helm.previous" | "helm.next" if tiles => {
                let by = if command == "helm.previous" { -1 } else { 1 };
                if let Some(i) = self.helm.deck.step(by, cx) {
                    self.helm.deck.jump(i, cx);
                }
                return true;
            }
            "helm.live" if tiles => {
                if let Some(key) = self.helm.deck.paused(cx).cloned() {
                    self.helm.deck.resume(&key, cx);
                }
                return true;
            }
            "focus.main" => {
                self.helm.sidebar = false;
                if page == Page::History {
                    history.focus(cx);
                } else if tiles {
                    if let Some(i) = self.helm.deck.step(0, cx) {
                        self.helm.deck.jump(i, cx);
                    }
                } else {
                    self.helm.table.focus(page, cx);
                }
                cx.invalidate();
                return true;
            }
            _ => return self.common_shortcut(command, cx),
        };
        self.helm_message(message, cx);
        true
    }

    pub(super) fn helm_shortcut(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if command == "request.review" {
            self.helm_open(true, cx);
        } else if let Some(i) = COMMANDS.iter().position(|&name| name == command) {
            if let Some((_, _, page)) = PAGES.get(i) {
                self.helm_message(Message::Page(*page), cx);
            } else {
                self.helm_message(Message::Page(Page::Overview), cx);
                self.helm_message(Message::Tiles(i == 4), cx);
            }
        } else {
            return self.helm_controls(command, cx);
        }
        true
    }

    pub(super) fn helm_menus(&self, cx: &Cx<Self>) -> Vec<Menu> {
        let narrow = f32::from(cx.viewport_size().width) < SIDEBAR_THRESHOLD;
        let mut view = Menu::new("View").item(if narrow && !self.helm.sidebar { "Show Sidebar" } else { "Hide Sidebar" }, "sidebar").enabled(narrow).separator();
        for (i, (label, _, page)) in PAGES.into_iter().enumerate() {
            view = shortcuts::numbered(view.item(label, COMMANDS[i]).checked(self.helm.view.page == page), i);
        }
        view = view.separator();
        for (i, name) in [(3, "Table"), (4, "Tiles")] {
            let selected = self.helm.view.page == Page::Overview && self.helm.view.tiles == (i == 4);
            view = shortcuts::numbered(view.item(name, COMMANDS[i]).checked(selected), i);
        }
        view = self.page_actions(view, cx);
        let current = &self.helm.view;
        let overview = current.page == Page::Overview;
        let tiles = self.active_tiles();
        let deck = &self.helm.deck;
        let history = &self.helm.history;
        let runs = current.page == Page::History;
        let maintenance = self.maintenance(cx);
        let group = history.group();
        let selected = self.helm_selection(cx);
        view = view
            .separator()
            .item(if current.folded || self.helm.table.short { "Expand Needs You" } else { "Collapse Needs You" }, "helm.fold")
            .enabled(overview && !tiles && self.helm.table.has_requests)
            .separator()
            .item("Choose Leads…", "helm.leads")
            .enabled(tiles)
            .item("Previous Lead", "helm.previous")
            .enabled(tiles && deck.step(-1, cx).is_some())
            .item("Next Lead", "helm.next")
            .enabled(tiles && deck.step(1, cx).is_some())
            .item("Go Live", "helm.live")
            .enabled(tiles && deck.paused(cx).is_some());
        let go = olo_kit::history::go_items(Menu::new("Go"), self.can_go(-1), self.can_go(1))
            .separator()
            // (Third in Go, matching a project window's Go menu.)
            .item("Switch Project…", "project.switch")
            .enabled(!self.navigation_blocked())
            .item(selected.as_ref().map_or("Open", |(_, label)| *label), "files:open")
            .enabled(selected.is_some())
            .item("Review…", "request.review")
            .separator()
            .item("Reconnect", "helm.reconnect")
            .enabled(maintenance.as_ref().is_some_and(|key| key.link == Link::Reconnect))
            .item("Update…", "helm.update")
            .enabled(maintenance.is_some_and(|key| key.link == Link::Update))
            .separator()
            .item(group.map_or("Show All Runs", |(title, _)| title), "helm.runs")
            .enabled(runs && group.is_some())
            .item("Load Earlier Runs", "helm.earlier")
            .enabled(runs && history.earlier)
            .item("Try Again", "helm.retry")
            .enabled(runs && history.retry)
            .separator();
        let go = self.places(go)
            .separator()
            .item("Project", "project");
        vec![
            Menu::new("Armada").app_items(None).item("Manage Hosts…", "host.manage").item("Set Up New Host…", "host.setup").close_quit(),
            Menu::new("Edit")
                .item("Copy", "terminal.copy")
                .key("c")
                .item("Paste", "terminal.paste")
                .key("v")
                .item("Select All", "terminal.select_all")
                .key("a")
                .separator()
                .item("Find…", "edit.find")
                .key("f")
                .item("Filter Options…", "filter.options")
                .enabled(overview)
                .item("Clear Filters", "filter.clear")
                .enabled(!current.query.is_empty() || current.active_only || current.needs)
                .separator()
                .item("Active Projects Only", "filter.active")
                .checked(current.active_only)
                .enabled(overview)
                .item("With Open Requests", "filter.requests")
                .checked(current.needs)
                .enabled(overview),
            Menu::new("Project").item("New Project…", "project.new"),
            view,
            go.keyed_as("mode.switch"),
        ]
    }
}
