//! Search a snapshot of connected workspaces. A row names the original
//! connection, session, tab and pane even if a later update reorders them.

use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, px,
    widgets::{Button, Column, ColumnListView, ListModel, SegmentedControl, StringView, TextControl, TextField, TextFieldEvent, text_field},
};
use olo_rex_client::{ControlClient, ProcessOwner, ProgramStatusRecord, SessionView};
use olo_sync::Mutex;
use tokio::sync::oneshot;

use crate::{
    agent::AgentActivity,
    hub::{BlockKey, BlockRuntime, HubState, client::Source},
    ui,
};

#[cfg(test)]
#[path = "switcher_tests.rs"]
mod tests;

pub(crate) struct WorkspaceChoice {
    pub host: String,
    pub connection: ControlClient,
    pub session: Option<String>,
    pub tab: Option<String>,
    pub pane: Option<String>,
    pub new_window: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Scope {
    Hosts,
    Sessions,
    Panes,
    Combined,
}

impl Scope {
    fn new(provider: &str, combined: bool) -> Result<Self, String> {
        match provider {
            "session.new.on_host" => Ok(Self::Hosts),
            "session.switch" | "pane.go_to" | "app.view_activity" if combined => Ok(Self::Combined),
            "session.switch" => Ok(Self::Sessions),
            "pane.go_to" => Ok(Self::Panes),
            _ => Err("Unknown workspace picker.".into()),
        }
    }

    fn initial_section(self, provider: &str) -> Section {
        match (self, provider) {
            (Self::Combined, "session.switch") => Section::Sessions,
            (Self::Combined, "app.view_activity") => Section::Activity,
            _ => Section::All,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Hosts => "New Session on Host",
            Self::Sessions => "Switch Sessions",
            Self::Panes => "Go to Pane",
            Self::Combined => "Go to Anything",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Section {
    All,
    Sessions,
    Panes,
    Activity,
    Tabs,
}

impl Section {
    const ITEMS: [Self; 5] = [Self::All, Self::Sessions, Self::Panes, Self::Activity, Self::Tabs];

    fn shortcut(event: &KeyDownEvent, command: bool) -> Option<Self> {
        let key = &event.keystroke;
        if command || key.composing || key.modifiers != olo_kit::Modifiers::control() {
            return None;
        }
        Self::ITEMS.get(key.key.parse::<usize>().ok()?).copied()
    }

    fn accepts(self, row: &Row) -> bool {
        match self {
            Self::All => true,
            Self::Sessions => row.address.session.is_some() && row.address.tab.is_none(),
            Self::Panes => row.address.pane.is_some() && row.report.is_none(),
            Self::Activity => row.activity.is_some(),
            Self::Tabs => row.address.tab.is_some() && row.address.pane.is_none(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Address {
    host: String,
    session: Option<String>,
    tab: Option<String>,
    pane: Option<String>,
}

impl Address {
    fn exists(&self, view: &SessionView) -> bool {
        if self.session.as_ref() != Some(&view.session_id) {
            return false;
        }
        match (&self.tab, &self.pane) {
            (None, None) => true,
            (Some(tab), None) => view.windows.iter().any(|window| window.window_id == *tab),
            (Some(tab), Some(pane)) => view.find_block(pane).is_some_and(|(window, _, block)| window.window_id == *tab && block.availability.as_ref().is_none_or(|a| a.is_ready())),
            _ => false,
        }
    }
}

// A pane can have several reporting processes. Keep only their public
// labels and enough identity to reject a choice after the process leaves.
struct Report {
    block: Weak<Mutex<BlockRuntime>>,
    id: Option<String>,
    owner: Option<ProcessOwner>,
    updated_at: String,
}

struct Row {
    address: Address,
    name: String,
    location: String,
    program: String,
    activity: Option<u8>,
    search: String,
    report: Option<Box<Report>>,
}

impl Row {
    fn new(address: Address, name: String, location: String, program: String) -> Self {
        let search = format!(
            "{name} {location} {program} {} {} {} {}",
            address.host,
            address.session.as_deref().unwrap_or_default(),
            address.tab.as_deref().unwrap_or_default(),
            address.pane.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        Self { address, name, location, program, activity: None, search, report: None }
    }

    fn with_activity(address: Address, name: String, location: String, program: String, activity: Option<AgentActivity>) -> Self {
        let Some(activity) = activity else { return Self::new(address, name, location, program) };
        let (rank, text) = match activity {
            AgentActivity::Blocked => (0, "Waiting"),
            AgentActivity::Error => (1, "Error"),
            AgentActivity::Working => (2, "Working"),
            AgentActivity::Done => (3, "Done"),
            AgentActivity::Idle => (4, "Idle"),
        };
        let text = olo_kit::words::tr(text);
        let mut row = Self::new(address, name, location, if program.is_empty() { text.into() } else { format!("{text} · {program}") });
        row.activity = Some(rank);
        row
    }

    fn reporting(block: &Arc<Mutex<BlockRuntime>>, record: &ProgramStatusRecord, address: &Address, place: &str, pane: &str) -> Self {
        let label = |s: &str| olo_kit::style::one_line(s.trim()).chars().take(80).collect::<String>();
        let app = record.effective_app.as_deref().or(record.app.as_deref()).map(label).unwrap_or_default();
        let owner = record.owner.as_ref().map(|p| format!("{} {}", label(&p.name), p.pid)).unwrap_or_default();
        let title = record.title.as_deref().map(label).unwrap_or_default();
        let fallback = olo_kit::words::tr("Activity");
        let name = [title.as_str(), app.as_str(), owner.as_str(), pane].into_iter().find(|s| !s.is_empty()).unwrap_or(fallback);
        let program = [app.as_str(), owner.as_str()].into_iter().filter(|s| !s.is_empty() && *s != name).collect::<Vec<_>>().join(" · ");
        let activity = AgentActivity::from_records(std::slice::from_ref(record)).map(|(activity, _)| activity);
        let mut row = Self::with_activity(address.clone(), name.into(), place.into(), program, activity);
        row.report = Some(Box::new(Report { block: Arc::downgrade(block), id: record.id.clone(), owner: record.owner.clone(), updated_at: record.updated_at.clone() }));
        row
    }

    fn report_current(&self, state: &HubState) -> bool {
        let Some(report) = &self.report else { return true };
        let (Some(session), Some(pane)) = (&self.address.session, &self.address.pane) else { return false };
        let key = BlockKey { host_key: self.address.host.clone(), session_id: session.clone(), block_id: pane.clone() };
        let Some(block) = state.blocks.get(&key).filter(|block| report.block.ptr_eq(&Arc::downgrade(block))) else { return false };
        block.lock().unwrap_or_else(|e| e.into_inner()).program_statuses.iter().any(|r| r.id == report.id && r.owner == report.owner && (r.owner.is_some() || r.updated_at == report.updated_at))
    }

    fn matches(&self, query: &str) -> bool {
        query.split_whitespace().all(|token| self.search.contains(token))
    }
}

struct PaneInfo {
    name: String,
    program: String,
    activity: Option<AgentActivity>,
    reports: Vec<Row>,
}

fn add_session(rows: &mut Vec<Row>, scope: Scope, host: &str, host_title: &str, session: &SessionView, title: &str, describe: impl Fn(&BlockKey, &Address, &str) -> Option<PaneInfo>) {
    let session_name = if title.is_empty() { &session.session_id } else { title };
    let address = Address { host: host.into(), session: Some(session.session_id.clone()), tab: None, pane: None };
    if scope != Scope::Panes {
        rows.push(Row::new(address.clone(), session_name.into(), host_title.into(), String::new()));
    }
    if scope == Scope::Sessions {
        return;
    }
    for (index, tab) in session.windows.iter().enumerate() {
        let tab_name = if tab.label.is_empty() { format!("Tab {}", index + 1) } else { tab.label.clone() };
        if scope == Scope::Combined {
            let tab_address = Address { tab: Some(tab.window_id.clone()), ..address.clone() };
            rows.push(Row::new(tab_address, tab_name.clone(), format!("{host_title} · {session_name}"), String::new()));
        }
        let place = format!("{host_title} · {session_name} · {tab_name}");
        for (number, pane) in tab.all_blocks().enumerate() {
            if pane.availability.as_ref().is_some_and(|status| !status.is_ready()) {
                continue;
            }
            let key = BlockKey { host_key: host.into(), session_id: session.session_id.clone(), block_id: pane.block_id.clone() };
            let address = Address { tab: Some(tab.window_id.clone()), pane: Some(pane.block_id.clone()), ..address.clone() };
            let PaneInfo { name, mut program, activity, reports } =
                describe(&key, &address, &place).unwrap_or_else(|| PaneInfo { name: pane.label.clone(), program: String::new(), activity: None, reports: Vec::new() });
            let name = if name.is_empty() { format!("Pane {}", number + 1) } else { name };
            if scope != Scope::Combined {
                program.clear();
            }
            let mut pane = Row::with_activity(address, name, place.clone(), program, activity.filter(|_| scope == Scope::Combined));
            if !reports.is_empty() {
                pane.activity = None;
            }
            rows.push(pane);
            rows.extend(reports);
        }
    }
}

struct Choices {
    rows: Vec<Row>,
    sources: HashMap<String, Source>,
}

fn snapshot(state: &HubState, scope: Scope) -> Choices {
    let mut sources = HashMap::new();
    let mut rows = Vec::new();
    let mut hosts: Vec<_> = state.hosts.values().collect();
    hosts.sort_by_key(|h| (!h.is_local, &h.label, &h.key));
    for host in hosts {
        let Some(source) = Source::capture(state, &host.key) else { continue };
        sources.insert(host.key.clone(), source);
        let title = if host.label.is_empty() || host.key == host.label { host.key.clone() } else { format!("{} ({})", host.label, host.key) };
        if scope == Scope::Hosts {
            let address = Address { host: host.key.clone(), session: None, tab: None, pane: None };
            rows.push(Row::new(address, title, if host.is_local { "Local" } else { "Remote" }.into(), String::new()));
            continue;
        }
        for summary in &host.session_summaries {
            let Some(session) = host.sessions.get(&summary.session_id) else { continue };
            add_session(&mut rows, scope, &host.key, &title, session, &summary.label, |key, address, place| {
                let runtime = state.blocks.get(key)?;
                let block = runtime.lock().unwrap_or_else(|e| e.into_inner());
                let program = block.program_title();
                let name = crate::hub::pane_title(&block.title, &block.label, program.as_deref(), "");
                let state_of_pane = block.display_activity();
                let activity = (state_of_pane != AgentActivity::Idle || block.runs_agent() || state.settings.activity_include_idle).then_some(state_of_pane);
                let reports = if scope == Scope::Combined { block.program_statuses.iter().map(|r| Row::reporting(runtime, r, address, place, &name)).collect() } else { Vec::new() };
                Some(PaneInfo { name, program: program.unwrap_or_default(), activity, reports })
            });
        }
    }
    Choices { rows, sources }
}

pub(crate) fn workspace_choice(provider: &str) -> Result<oneshot::Receiver<WorkspaceChoice>, String> {
    let combined = crate::alternate::profile().is_some() && crate::settings::otalk::current().new_quick_switcher();
    let scope = Scope::new(provider, combined)?;
    let (answer, receive) = oneshot::channel();
    let permit = ui::automation::Permit::current();
    let decision = permit.clone();
    let options = WindowOptions::new(scope.title(), 560., 392.).min_size(380., 260.).floating();
    let section = scope.initial_section(provider);
    let handle = olo_kit::open_window(options, move |cx| Picker::new(scope, section, answer, decision, cx));
    if let Some(permit) = permit {
        permit.prompt(&handle)?;
    }
    Ok(receive)
}

enum Msg {
    Ready(Choices),
    Filter,
    Submit,
}

fn selected_after_filter(rows: &[Row], keep: Option<usize>, visible: &[usize], query: &str) -> Option<usize> {
    if query.is_empty() {
        return keep.and_then(|old| visible.iter().position(|&row| row == old)).or_else(|| (!visible.is_empty()).then_some(0));
    }
    // A word can also occur in the host, program or ID. Prefer a whole
    // destination ID, then a complete name. Keep the selection among ties.
    visible
        .iter()
        .enumerate()
        .min_by_key(|&(_, &i)| {
            let row = &rows[i];
            let a = &row.address;
            let id = a.pane.as_ref().or(a.tab.as_ref()).or(a.session.as_ref()).unwrap_or(&a.host);
            (!super::exact_name(id, query), !super::exact_name(&row.name, query), keep != Some(i))
        })
        .map(|(index, _)| index)
}

struct Picker {
    scope: Scope,
    section: Section,
    answer: Option<oneshot::Sender<WorkspaceChoice>>,
    permit: Option<ui::automation::Permit>,
    field: Child<TextField>,
    choices: Option<Choices>,
    list: ListModel,
    visible: Vec<usize>,
    revision: u64,
    query: String,
    error: Option<String>,
}

impl Picker {
    fn new(scope: Scope, section: Section, answer: oneshot::Sender<WorkspaceChoice>, permit: Option<ui::automation::Permit>, cx: &mut Cx<Self>) -> Self {
        let hint = match scope {
            Scope::Hosts => "Find a connected host…",
            Scope::Sessions => "Find a session or host…",
            Scope::Panes => "Find a pane, tab or session…",
            Scope::Combined => "Find a session, pane or process…",
        };
        let field = text_field(cx, |f| f.name("Search").hint(hint));
        cx.subscribe(&field, |_: &mut Self, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed => cx.send(Msg::Filter),
            TextFieldEvent::Entered => cx.send(Msg::Submit),
            _ => {}
        });
        field.focus(cx);
        let to = cx.messenger();
        ui::the_hub().rt.spawn_blocking(move || {
            let choices = snapshot(&ui::the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), scope);
            to.send(Msg::Ready(choices));
        });
        Self { scope, section, answer: Some(answer), permit, field, choices: None, list: ListModel::new(false), visible: Vec::new(), revision: 0, query: String::new(), error: None }
    }

    fn filter(&mut self, cx: &mut Cx<Self>) {
        self.revision += 1;
        let keep = self.list.selected_row().and_then(|i| self.visible.get(i).copied());
        self.query = self.field.read(cx).text().trim().to_lowercase();
        self.visible.clear();
        if let Some(choices) = &self.choices {
            self.visible.extend(choices.rows.iter().enumerate().filter_map(|(i, r)| (self.section.accepts(r) && r.matches(&self.query)).then_some(i)));
            if self.section == Section::Activity {
                self.visible.sort_by_key(|&i| choices.rows[i].activity);
            }
        }
        self.list = ListModel::new(false);
        if let Some(choices) = &self.choices
            && let Some(index) = selected_after_filter(&choices.rows, keep, &self.visible, &self.query)
        {
            self.list.select_row(index);
            if index > 0 {
                self.list.scroll().reveal_span(px(index as f32 * m::LIST_ROW), px((index + 1) as f32 * m::LIST_ROW));
            }
        }
        self.error = None;
        cx.invalidate();
    }

    fn row(&self, index: usize) -> Option<&Row> {
        self.choices.as_ref()?.rows.get(*self.visible.get(index)?)
    }

    fn set_section(&mut self, section: Section, cx: &mut Cx<Self>) {
        if self.section != section {
            self.section = section;
            self.filter(cx);
        }
    }

    fn choose(&mut self, index: usize, new_window: bool, cx: &mut Cx<Self>) {
        if self.query != self.field.read(cx).text().trim().to_lowercase() || self.list.selected_row() != Some(index) {
            return;
        }
        let Some(row) = self.row(index) else { return };
        let address = &row.address;
        let Some(source) = self.choices.as_ref().and_then(|c| c.sources.get(&address.host)) else { return };
        let current = {
            let state = ui::the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            source.current(&state) && row.report_current(&state) && address.session.as_ref().is_none_or(|id| state.hosts[&address.host].sessions.get(id).is_some_and(|session| address.exists(session)))
        };
        if !current {
            self.error = Some("This destination is no longer available.".into());
            cx.invalidate();
            return;
        }
        let choice = WorkspaceChoice {
            host: address.host.clone(),
            connection: source.control.clone(),
            session: address.session.clone(),
            tab: address.tab.clone(),
            pane: address.pane.clone(),
            new_window: new_window && self.scope == Scope::Combined,
        };
        if let Some(answer) = self.answer.take()
            && self.permit.as_ref().is_none_or(|permit| permit.waiting().is_ok())
        {
            let _ = answer.send(choice);
        }
        cx.request_close();
    }
}

impl View for Picker {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Ready(choices) => {
                self.choices = Some(choices);
                self.filter(cx);
            }
            Msg::Filter => self.filter(cx),
            Msg::Submit => {
                if let Some(row) = self.list.selected_row() {
                    self.choose(row, false, cx);
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let width = f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET - 24.;
        let (first, second) = match self.scope {
            Scope::Hosts => ("Host", "Location"),
            Scope::Sessions => ("Session", "Host"),
            Scope::Panes => ("Pane", "Host and tab"),
            Scope::Combined => ("Name", "Location"),
        };
        let program_width = if self.scope == Scope::Combined { width * 0.24 } else { 0. };
        let mut columns = vec![Column::new(first, (width - program_width) * 0.47).no_sort(), Column::new(second, (width - program_width) * 0.53).no_sort()];
        if program_width > 0. {
            columns.push(Column::new("Process", program_width).no_sort());
        }
        let empty = match &self.choices {
            None => "Reading workspaces…",
            Some(choices) if choices.rows.is_empty() => match self.scope {
                Scope::Hosts => "No connected hosts",
                Scope::Panes => "No available panes",
                _ => "No open sessions",
            },
            _ if self.section == Section::Activity && self.query.is_empty() => "No activity",
            _ => "No matches",
        };
        let revision = self.revision;
        let list = ColumnListView::new(cx, "rex-destinations", &self.list, columns, self.visible.len(), |v: &Self, cell, g| {
            let Some(row) = v.row(cell.row) else { return };
            cell.text(
                g,
                match cell.column {
                    0 => row.name.clone(),
                    1 => row.location.clone(),
                    _ => row.program.clone(),
                },
            );
        })
        .empty_text(empty)
        .on_select(cx.listener(|v: &mut Self, _, cx| {
            v.error = None;
            cx.invalidate();
        }))
        .on_open(cx.listener(move |v: &mut Self, index: &usize, cx| {
            if revision == v.revision {
                v.choose(*index, false, cx);
            }
        }));
        let selected = self.list.selected_row().and_then(|i| self.row(i));
        let details = self.error.clone().unwrap_or_else(|| {
            selected
                .map(|r| {
                    [r.address.host.as_str(), r.address.session.as_deref().unwrap_or_default(), r.address.tab.as_deref().unwrap_or_default(), r.address.pane.as_deref().unwrap_or_default()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
                .unwrap_or_default()
        });
        let action = if self.scope == Scope::Hosts { "New Session" } else { "Switch" };
        let sections = (self.scope == Scope::Combined).then(|| {
            SegmentedControl::new("rex-search-scope", ["All", "Sessions", "Panes", "Activity", "Tabs"], self.section as usize).width(width + 24.).on_choose(cx.listener(
                |v: &mut Self, index: &usize, cx| {
                    if let Some(section) = Section::ITEMS.get(*index) {
                        v.set_section(*section, cx);
                    }
                },
            ))
        });
        let new_window = (self.scope == Scope::Combined).then(|| {
            Button::new("New Window").enabled(selected.is_some()).on_click(cx.listener(move |v: &mut Self, _, cx| {
                if revision == v.revision
                    && let Some(row) = v.list.selected_row()
                {
                    v.choose(row, true, cx);
                }
            }))
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .capture_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.composing || v.field.read(cx).is_composing() {
                    return;
                }
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    cx.request_close();
                    return;
                }
                if v.scope == Scope::Combined {
                    if let Some(section) = Section::shortcut(e, super::cmd_held(&e.keystroke)) {
                        cx.capture_press(e);
                        if !e.is_held {
                            v.set_section(section, cx);
                        }
                        return;
                    }
                    let key = &e.keystroke;
                    if key.key == "enter" && !key.modifiers.alt && (key.modifiers.platform || super::command_held(key)) {
                        cx.capture_press(e);
                        if !e.is_held
                            && let Some(row) = v.list.selected_row()
                        {
                            v.choose(row, true, cx);
                        }
                        return;
                    }
                }
                let step = match e.keystroke.key.as_str() {
                    "up" | "down" if v.field.is_focused(cx) && !e.keystroke.modifiers.modified() => Some(e.keystroke.key == "down"),
                    _ if v.field.is_focused(cx) => ui::app().keymap.search_step(e, super::cmd_held(&e.keystroke), cx.physical_keycode()),
                    _ => ui::app().keymap.picker_step(e, super::cmd_held(&e.keystroke), cx.physical_keycode()),
                };
                let Some(forward) = step else { return };
                cx.stop_propagation();
                if let Some(current) = v.list.selected_row() {
                    let next = if forward { (current + 1).min(v.visible.len().saturating_sub(1)) } else { current.saturating_sub(1) };
                    v.list.select_row(next);
                    v.list.reveal(cx, next);
                    v.error = None;
                    cx.invalidate();
                }
            }))
            .child(TextControl::new(cx, &self.field))
            .children(sections)
            .child(div().flex_1().min_h_0().child(list))
            .child(StringView::new(details).cut(true).dim(true))
            .child(
                div().flex().items_center().justify_end().gap(px(m::SPACING)).child(Button::new("Cancel").on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close()))).children(new_window).child(
                    Button::new(action).enabled(selected.is_some()).on_click(cx.listener(move |v: &mut Self, _, cx| {
                        if revision == v.revision
                            && let Some(row) = v.list.selected_row()
                        {
                            v.choose(row, false, cx);
                        }
                    })),
                ),
            )
    }
}
