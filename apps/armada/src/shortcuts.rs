//! Project order can change without renumbering saved tabs. The numbers
//! follow the sidebar from its top: the seven pages, then the agent shown.
use super::*;
use attachments::{AttachFor, AttachMsg};
use message_row::MessageFrom;
use screens_tab::ScreensMsg;

use MainTab::*;
#[rustfmt::skip]
pub(super) const SECTIONS: [MainTab; 8] = [Board, Pins, Activity, Vault, Integrations, TokenPool, Screens, Agent];

const NUMBERS: [&str; 8] = ["section.1", "section.2", "section.3", "section.4", "section.5", "section.6", "section.7", "section.8"];
const STATUS: [&str; 5] = ["status.list", "status.board", "status.fleet", "status.jobs", "status.ports"];

impl MainTab {
    fn command(self) -> &'static str {
        match self {
            Board => "tab.board",
            Pins => "tab.pins",
            Activity => "tab.activity",
            Agent => "tab.agent",
            Vault => "tab.vault",
            Integrations => "tab.integrations",
            TokenPool => "tab.pool",
            Screens => "tab.screens",
        }
    }
}

pub(super) fn numbered(menu: Menu, index: usize) -> Menu {
    menu.keyed_as(NUMBERS[index])
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    Unavailable,
    Agents,
    History(bool),
    Screens,
    Jobs,
    Integrations,
}

impl ArmadaApp {
    pub(super) fn places(&self, menu: Menu) -> Menu {
        let menu = menu.submenu(self.host_choices());
        let menu = if self.helm.active {
            menu
        } else {
            menu.submenu(self.people_menu().open_with("Who’s Here…", "presence.show"))
                .item("Show Lead", "lead.show")
                .enabled(self.project_lead().is_some())
                .separator()
                .item("Focus Agent Tree", "focus.tree")
                .enabled(self.conn.is_some())
        };
        menu.item("Focus Main View", "focus.main").item("Focus Menu Bar", "focus.menu")
    }

    fn filter_target(&self, cx: &Cx<Self>) -> Filter {
        if self.conn.is_none() {
            return Filter::Unavailable;
        }
        if self.side_pane.showing() && (self.agent_list.is_focused(cx) || self.sidebar_search_drawn && self.sidebar_search.read(cx).is_focused(cx)) {
            return Filter::Agents;
        }
        match self.tab {
            Board if self.board_pane.view == board::BoardView::Jobs && !self.jobs.is_empty() => Filter::Jobs,
            Screens if self.screens_ready() && self.screens_pane.has_any_screens() => {
                let pane = &self.screens_pane;
                if !pane.main_list().is_focused(cx)
                    && !pane.search_focused(cx)
                    && let Some(filtered) = pane.history_filtered(cx)
                {
                    return Filter::History(filtered);
                }
                Filter::Screens
            }
            Integrations if self.integrations.filter_drawn => Filter::Integrations,
            _ if self.shown_project().is_some() || !self.agents.is_empty() || self.project_file_managers().next().is_some() => Filter::Agents,
            _ => Filter::Unavailable,
        }
    }

    pub(super) fn filters(&self, menu: Menu, cx: &Cx<Self>) -> Menu {
        let target = self.filter_target(cx);
        let (clear, filtered) = match target {
            Filter::Jobs => ("Clear Job Filters", !self.jobs_pane.query.is_empty()),
            Filter::Screens => ("Clear Screen Filters", !self.screens_pane.query().is_empty()),
            Filter::History(filtered) => ("Clear History Filters", filtered),
            Filter::Integrations => ("Clear Search", !self.integrations.filter.read(cx).text().is_empty()),
            Filter::Agents => ("Clear Agent Filters", !self.sidebar_query.is_empty()),
            Filter::Unavailable => ("Clear Filters", false),
        };
        let (label, stopped) = match target {
            Filter::Screens | Filter::History(_) => ("Show Stopped Screens", self.screens_pane.show_stopped()),
            Filter::Unavailable => ("Show Stopped", false),
            _ => ("Show Stopped Agents", self.sidebar_show_stopped),
        };
        menu.item("Filter Options…", "filter.options")
            .enabled(!matches!(target, Filter::Unavailable | Filter::Integrations))
            .item(clear, "filter.clear")
            .enabled(filtered)
            .separator()
            .item("Waiting on You", "filter.waiting")
            .enabled(target != Filter::Unavailable)
            .item(label, "filter.stopped")
            .checked(stopped)
            .enabled(target != Filter::Unavailable)
    }

    fn options(&mut self, cx: &mut Cx<Self>) {
        let screens = match self.filter_target(cx) {
            Filter::Jobs => return self.jobs_pane.first_filter.focus(cx),
            Filter::Integrations | Filter::Unavailable => return,
            Filter::History(_) => {
                self.screen_shortcut("screens.filter", cx);
                return;
            }
            Filter::Screens => {
                self.screens_message(ScreensMsg::ShowList, cx);
                self.screens_pane.focus_search(cx);
                true
            }
            Filter::Agents => {
                self.find_agents(cx);
                false
            }
        };
        let view = cx.view_ref();
        cx.on_next_frame(move |cx| view.update(cx, move |app, cx| app.open_filter_options(screens, cx)));
    }

    fn host_choices(&self) -> Menu {
        let helm = self.helm.active;
        let selected = if helm { self.helm.scoped_host() } else { self.config.active_host_id.as_ref() };
        let mut menu = Menu::new("Choose Host").open_with("Choose Host…", "host.choose");
        if helm && !self.config.hosts.is_empty() {
            menu = menu.item("All Hosts", "host.all").checked(selected.is_none()).separator();
        }
        // (In a project, another host is another place: not while the window asks.)
        let held = !helm && self.question_open();
        for host in &self.config.hosts {
            menu = menu.item(host.shown_label(), format!("host.choose:{}", host.id)).checked(selected == Some(&host.id)).enabled(!held || selected == Some(&host.id));
        }
        menu
    }

    pub(super) fn people_menu(&self) -> Menu {
        let mut menu = Menu::new("Who’s Here").item("You", "who.you").enabled(false);
        // (Someone in another project is another place: not while the window asks.)
        let held = self.question_open();
        for other in self.people.others() {
            let elsewhere = other.at.as_ref().is_some_and(|at| at.tree_id != self.active_tree);
            menu = menu.item(other.someone.name.clone(), format!("who.go:{}", other.someone.handle)).enabled(other.at.is_some() && !(held && elsewhere));
            if !other.where_said.is_empty() {
                menu = menu.detail(other.where_said.clone());
            }
        }
        menu
    }

    pub(super) fn common_shortcut(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "host.choose" => return olo_kit::menu::open_submenu(cx, command),
            "host.all" if self.helm.active => self.helm_message(helm::Message::Host(None), cx),
            _ => {
                let Some(id) = command.strip_prefix("host.choose:") else { return self.page_command(command, cx) };
                let Some(i) = self.config.hosts.iter().position(|host| host.id == id) else { return false };
                if self.helm.active {
                    self.helm_message(helm::Message::Host(Some(id.to_owned())), cx);
                } else if !self.question_open() || self.config.active_host_id.as_deref() == Some(id) {
                    // (Another host while the window asks: its item is dimmed, and a
                    // key or an agent that sends the command gets nothing either.)
                    self.message(Msg::SelectHost(i), cx);
                }
            }
        }
        true
    }

    pub(super) fn shortcut_context(&self, cx: &mut Cx<Self>) {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let remote = self.focused_screen(cx).is_some_and(|pane| pane.read(cx).controlling());
        let context = (!remote).then(|| {
            let mut state = DefaultHasher::new();
            (self.connect_generation, self.project_generation, self.helm.active, self.tab.index(), &self.selected_agent, self.selected_files).hash(&mut state);
            state.finish()
        });
        olo_kit::menu::chord_context(cx, context, 0.);
    }

    pub(super) fn section_menu(&self, id: &'static str, name: &'static str, badges: &[badges::Badge], cx: &Cx<Self>) -> MenuField {
        let names = SECTIONS
            .iter()
            .map(|tab| {
                let i = tab.index();
                let title = olo_kit::words::tr(LONG_TABS[i]);
                match &badges[i] {
                    Some((n, _)) => format!("{title} ({n})").into(),
                    None => title.into(),
                }
            })
            .collect();
        MenuField::new(id, names, SECTIONS.iter().position(|&t| t == self.tab).unwrap()).name(name).on_change(cx.msg_with(|i: &usize| Msg::SelectTab(SECTIONS[*i].index())))
    }

    pub(super) fn sections(&self, mut menu: Menu, cx: &Cx<Self>) -> Menu {
        for (i, tab) in SECTIONS.into_iter().enumerate() {
            menu = menu.item(LONG_TABS[tab.index()], tab.command()).checked(self.tab == tab);
            menu = numbered(menu, i);
        }
        let mut views = Menu::new("Status Views");
        for (i, command) in STATUS.into_iter().enumerate() {
            views = views.item(board::VIEWS[i], command).checked(self.tab == Board && self.board_pane.view.index() == i);
        }
        self.page_actions(menu, cx).separator().submenu(views)
    }

    pub(super) fn find_agents(&mut self, cx: &mut Cx<Self>) {
        if self.side_pane.collapsed() {
            self.side_pane.toggle();
        }
        self.side_pane.show_pane();
        self.sidebar_find_requested = true;
        self.sidebar_search.update(cx, |s, cx| s.focus(cx));
        cx.invalidate();
    }

    pub(super) fn visible_bar(&self) -> Option<MessageFrom> {
        if self.is_disconnected() || self.helm.active || self.back_in_page() {
            return None;
        }
        match self.tab {
            Agent if self.shown_file_manager().is_none() && self.current_agent_ref().is_some_and(|a| a.cli != CliKind::Command) => Some(MessageFrom::Agent),
            Board if self.status_bar_drawn => Some(MessageFrom::Status),
            Pins if self.pins_bar_drawn => Some(MessageFrom::Pins),
            _ => None,
        }
    }

    pub(super) fn attach_target(&self, cx: &Cx<Self>) -> Option<AttachFor> {
        if self.tab == Pins && self.pins_pane.attach_keyboard.is_some() {
            return self.focused_pin_attachment();
        }
        self.active_message_bar(cx).filter(|&from| self.bar_refuses_files(from).is_none()).map(AttachFor::Bar)
    }

    pub(super) fn project_shortcut(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if let Some(i) = STATUS.iter().position(|&name| name == command) {
            // (On Status already, the page is only brought in front of the sidebar:
            // choosing the page again put away a question over the view already shown.)
            if self.tab == Board {
                self.side_pane.show_rest();
            } else {
                self.message(Msg::SelectTab(Board.index()), cx);
            }
            self.message(Msg::Board(board::BoardMsg::View(i)), cx);
        } else if let Some(tab) = SECTIONS.iter().find(|tab| tab.command() == command) {
            self.message(Msg::SelectTab(tab.index()), cx);
        } else {
            match command {
                "agent.send_key" | "agent.effort" | "term.colors" | "presence.show" | "project.actions" | "screens.speed" => {
                    olo_kit::menu::open_submenu(cx, command);
                }
                "agent.answer_terminal" => {
                    if let Some(question) = self.standing.clone() {
                        self.message(Msg::AnswerInTerminal(question), cx);
                    }
                }
                "agent.stop_auto" => {
                    if self.tab == Agent
                        && let Some(agent) = self.current_agent_ref()
                        && let Some((1.., told)) = self.counting(agent)
                        && let Some(run) = agent_head::Run::new(self, agent)
                    {
                        self.message(Msg::StopAutoAnswer(run, told.approval_id, told.request), cx);
                    }
                }
                _ if let Some(handle) = command.strip_prefix("who.go:") => self.message(Msg::GoToPerson(handle.to_owned()), cx),
                "lead.show" => {
                    if let Some(lead) = self.project_lead() {
                        self.message(Msg::ShowAgent(lead.handle.clone()), cx);
                    }
                }
                "focus.tree" => {
                    if self.side_pane.collapsed() {
                        self.side_pane.toggle();
                    }
                    // (A row of the tree has the sidebar's selection only while what it
                    // names is shown. From another page what the tree showed last comes back
                    // first, as the eighth place brings it, so the keyboard lands on a
                    // row that is lit.)
                    if self.banded_side_key().is_none() && (self.selected_agent.is_some() || self.selected_files.is_some()) {
                        self.message(Msg::SelectTab(Agent.index()), cx);
                    }
                    self.side_pane.show_pane();
                    self.agent_list.focus(cx);
                    // (Its row may be scrolled out of sight.)
                    self.reveal_side_selection = true;
                    cx.invalidate();
                }
                "focus.main" => {
                    self.side_pane.show_rest();
                    self.give_tab_keyboard(cx);
                    cx.invalidate();
                }
                "host.connect" if self.is_disconnected() => self.message(Msg::RetryConnect, cx),
                "host.connect" if self.project_unread.is_some() => self.message(Msg::ReadProjectAgain, cx),
                "host.software" if !self.standalone => self.message(Msg::RunUpdateAction(update_bar::UpdateAction::OpenAboutOlo), cx),
                "filter.options" => self.options(cx),
                "filter.clear" => match self.filter_target(cx) {
                    Filter::Unavailable => {}
                    Filter::History(_) => {
                        self.screen_shortcut("screens.clear", cx);
                    }
                    Filter::Jobs => self.message(Msg::Jobs(jobs_view::JobsMsg::Filtered(String::new())), cx),
                    Filter::Screens => self.message(Msg::Screens(ScreensMsg::Filtered(String::new())), cx),
                    Filter::Integrations => {
                        self.integrations.filter.update(cx, |field, cx| field.set_text("", cx));
                        self.message(Msg::Integrations(integrations_tab::Action::Filter), cx);
                    }
                    Filter::Agents => self.message(Msg::SidebarFiltered(String::new()), cx),
                },
                "filter.waiting" => {
                    self.find_agents(cx);
                    let mut query = self.sidebar_query.clone();
                    olo_kit::search::set_filter(&mut query, sidebar_filter::SIDEBAR_KEYS, "state", &["waiting"]);
                    self.message(Msg::SidebarFiltered(query), cx);
                }
                "filter.stopped" if matches!(self.filter_target(cx), Filter::Screens | Filter::History(_)) => {
                    self.message(Msg::Screens(ScreensMsg::ShowStopped(!self.screens_pane.show_stopped())), cx)
                }
                "filter.stopped" => self.message(Msg::SidebarShowStopped(!self.sidebar_show_stopped), cx),
                "message.remove" => self.focus_remove(cx),
                c if c.starts_with("screens.") => return self.screen_shortcut(c, cx),
                "edit.agents" => self.find_agents(cx),
                "message.focus" => {
                    if let Some(from) = self.visible_bar() {
                        self.message_row(from).field.focus(cx);
                    }
                }
                "message.attach" => {
                    if let Some(target) = self.attach_target(cx) {
                        self.attach_message(AttachMsg::Choose(target), cx);
                    }
                }
                "request.review" => self.review_request(cx),
                "job.toggle_lock" => {
                    if self.job_lock_visible() {
                        self.message(Msg::Jobs(jobs_view::JobsMsg::ToggleLock), cx);
                    }
                }
                _ => return self.common_shortcut(command, cx),
            }
        }
        true
    }
}

pub(super) fn command_held(k: &olo_kit::Keystroke) -> bool {
    k.modifiers.control && (olo_kit::right_control_held() || !olo_kit_base::keys::command_key())
}

// These change focus or the terminal that owns the next key. Keep a held
// press with the window even if its first press selected another view.
pub(super) fn window_command(command: &str) -> bool {
    command.starts_with("tab.")
        || command.starts_with("status.")
        || command.starts_with("helm.")
        || matches!(
            command,
            "helm"
                | "project"
                | "project.switch"
                | "request.review"
                | "edit.agents"
                | "edit.find"
                | "message.focus"
                | "message.attach"
                | "messages"
                | "messages.next-new"
                | "job.toggle_lock"
                | "agent.toggle_lock"
                | "agent.details"
                | "host.manage"
                | "terminal.new_in"
                | "lead.launch"
                | "preview"
                | "sidebar"
        )
}

// An unavailable lock or draft command must not become terminal input.
// Ordinary Ctrl keys and an unhandled Copy still belong to the program.
pub(super) fn reserved(k: &olo_kit::Keystroke) -> bool {
    ["terminal.lock", "request.review", "message.focus", "message.attach", "messages", "lead.launch", "preview", "agent.details", "edit.agents", "terminal.new_in"]
        .iter()
        .any(|cmd| olo_kit_base::keys::known(cmd, true).and_then(|e| e.keys?.0).is_some_and(|s| olo_kit::keys::pressed(&s, k)))
}
