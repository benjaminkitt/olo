//! Project order can change without renumbering saved tabs.
use super::*;
use attachments::{AttachFor, AttachMsg};
use message_row::MessageFrom;

use MainTab::*;
#[rustfmt::skip]
pub(super) const SECTIONS: [MainTab; 8] = [Board, Pins, Activity, Agent, Vault, Integrations, TokenPool, Screens];

// Files still owns the first four keys while its pane is in front.
const NUMBERS: [&str; 8] = ["files:view-icons", "files:view-mini", "files:view-list", "files:view-columns", "section.5", "section.6", "section.7", "section.8"];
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

impl ArmadaApp {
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

    pub(super) fn sections(&self, mut menu: Menu, files: bool) -> Menu {
        for (i, tab) in SECTIONS.into_iter().enumerate() {
            menu = menu.item(LONG_TABS[tab.index()], tab.command()).checked(self.tab == tab);
            if !files || i >= 4 {
                menu = numbered(menu, i);
            }
        }
        let mut views = Menu::new("Status Views");
        for (i, command) in STATUS.into_iter().enumerate() {
            views = views.item(board::VIEWS[i], command).checked(self.tab == Board && self.board_pane.view.index() == i);
        }
        menu.separator().submenu(views)
    }

    pub(super) fn find_agents(&mut self, cx: &mut Cx<Self>) {
        self.close_picker(cx);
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
            self.message(Msg::SelectTab(Board.index()), cx);
            self.message(Msg::Board(board::BoardMsg::View(i)), cx);
        } else if let Some(tab) = SECTIONS.iter().find(|tab| tab.command() == command) {
            self.message(Msg::SelectTab(tab.index()), cx);
        } else {
            match command {
                "project.switch" => self.open_picker(cx),
                "edit.agents" => self.find_agents(cx),
                "message.focus" => {
                    if let Some(from) = self.visible_bar() {
                        self.close_picker(cx);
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
                _ => return false,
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
    ["terminal.lock", "request.review", "message.focus", "message.attach", "lead.launch", "preview", "agent.details", "edit.agents", "terminal.new_in"]
        .iter()
        .any(|cmd| olo_kit_base::keys::known(cmd, true).and_then(|e| e.keys?.0).is_some_and(|s| olo_kit::keys::pressed(&s, k)))
}
