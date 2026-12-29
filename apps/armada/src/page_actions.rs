//! View > Actions follows the page. Where the page has a menu on the
//! bar, open that menu so each command appears only once.

use super::*;
use board::{BoardMsg, BoardView};
use olo_kit::{menu, words::tr};

enum Page {
    Bar(&'static str),
    Status,
    Fleet,
    Ports,
    Pins,
    Vault,
    Integrations,
    Providers,
}

const MOVES: [&str; 4] = ["board.decisions", "board.blocked", "board.doing", "board.next"];

impl ArmadaApp {
    /// In a narrow tile the sidebar can take the whole page. The
    /// selection is still there when the person returns to the page.
    pub(super) fn page_actions_covered(&self) -> bool {
        self.side_pane.alone() && self.side_pane.showing() && matches!(self.action_page(), Page::Bar("Job" | "Screen") | Page::Vault)
    }

    fn sortable_list(&self, cx: &Cx<Self>) -> Option<&ListModel> {
        if self.helm.active || self.is_disconnected() {
            return None;
        }
        match self.tab {
            MainTab::Board if self.board_pane.view == BoardView::Jobs => self.job_sort_list(cx),
            MainTab::Board => self.board_pane.main_list(),
            MainTab::Activity if self.activity_sorts() => Some(&self.activity.list),
            MainTab::Vault => Some(self.vault_pane.main_list()),
            MainTab::Integrations if self.integrations.filter_drawn => Some(&self.integrations.list),
            MainTab::TokenPool if self.pool_account_list.is_focused(cx) => Some(&self.pool_account_list),
            MainTab::TokenPool => Some(&self.program_list),
            MainTab::Pins => self.pin_sort_list(cx),
            _ => None,
        }
        .filter(|list| list.has_sortable_header())
    }

    // The first notice drawn gets the key. A short window can have
    // different controls from the same notice in a taller one.
    pub(super) fn notice_target(&self, target: impl IntoElement) -> Element {
        let element = target.into_element();
        if self.notice_drawn.replace(true) { element } else { element.with_focus_handle(&self.notice_key) }
    }

    fn action_page(&self) -> Page {
        if self.helm.active {
            return Page::Bar("Go");
        }
        match self.tab {
            MainTab::Board => match self.board_pane.view {
                BoardView::List | BoardView::Board => Page::Status,
                BoardView::Fleet => Page::Fleet,
                BoardView::Jobs => Page::Bar("Job"),
                BoardView::Ports => Page::Ports,
            },
            MainTab::Pins => Page::Pins,
            MainTab::Activity => Page::Bar("Item"),
            MainTab::Agent if self.shown_file_manager().is_some() => Page::Bar("Files"),
            MainTab::Agent => Page::Bar("Agent"),
            MainTab::Vault => Page::Vault,
            MainTab::Integrations => Page::Integrations,
            MainTab::TokenPool => Page::Providers,
            MainTab::Screens => Page::Bar("Screen"),
        }
    }

    pub(super) fn page_actions(&self, view: Menu, cx: &Cx<Self>) -> Menu {
        if self.page_actions_covered() {
            return view;
        }
        let view = view.separator();
        let actions = || Menu::new("Actions").open_with("Actions…", "page.actions");
        let view = match self.action_page() {
            Page::Bar(_) => view.item("Actions…", "page.actions").enabled(self.helm.active || self.tab != MainTab::Screens || self.screens_ready()),
            Page::Status => {
                // (Behind the sidebar alone the commands keep their places, off:
                // `page_command` asks these menus again before it acts.)
                let shown = self.board_selection_shown();
                let selected = self.selected_board_items();
                let mut menu = actions();
                for (section, command) in board::SECTIONS.into_iter().zip(MOVES) {
                    menu = menu.item(board::move_label(section), command).enabled(shown && self.active_tree.is_some() && selected.iter().any(|e| e.section != section));
                }
                view.submenu(menu.separator().item("Show Selected Items", "board.reader").enabled(shown && !selected.is_empty() && self.active_split().is_some_and(|s| !s.gave_way())))
            }
            Page::Fleet => view.submenu(actions().submenu(self.fleet_destinations())),
            Page::Ports => view.submenu(self.port_actions(actions())),
            Page::Pins => view.submenu(self.pin_actions(actions(), cx)),
            Page::Vault => view.submenu(self.vault_actions(actions())),
            Page::Integrations => view.submenu(self.integration_actions(actions())),
            Page::Providers => view.submenu(self.provider_actions(actions())),
        };
        // (Activity's kinds, as its search's `kind:`.)
        let view = if self.tab == MainTab::Activity && !self.helm.active { view.submenu(self.activity_show_menu()) } else { view };
        view.item("Sort by Column…", "page.sort").enabled(self.sortable_list(cx).is_some()).item("Review Notice…", "page.notice").enabled(!self.helm.active && self.notice_drawn.get())
    }

    pub(super) fn page_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if command != "focus.menu" && self.page_actions_covered() {
            return false;
        }
        let page = self.action_page();
        match command {
            "focus.menu" => return menu::focus_menu_bar(cx),
            "page.actions" => {
                return match page {
                    Page::Bar(title) => menu::open_menu_by_key(cx, tr(title)),
                    _ => menu::open_submenu(cx, command),
                };
            }
            "page.sort" => {
                if let Some(list) = self.sortable_list(cx) {
                    list.focus_header(cx);
                }
            }
            "page.notice" => {
                if !self.helm.active && self.notice_drawn.get() {
                    self.notice_key.focus(cx);
                }
            }
            "fleet.choose" => return menu::open_submenu(cx, command),
            "vault.share" | "integrations.scope" | "providers.program" | "providers.mode" => {
                // A shortcut opens the same menu as a click. Keep View’s
                // submenu when the field gives way to a table or a narrow
                // window leaves out the button.
                let opened = match (page, command) {
                    (Page::Vault, "vault.share") => self.open_vault_share_menu(cx),
                    (Page::Integrations, "integrations.scope") => self.integrations.open_scope(cx),
                    (Page::Providers, "providers.program") => self.pool_pane.program_menu.open(cx),
                    (Page::Providers, "providers.mode") => self.pool_pane.mode_menu.open(cx),
                    _ => false,
                };
                return opened || menu::open_submenu(cx, command);
            }
            // Recheck the selection and the host when a menu left open
            // across an update sends its command.
            _ if !self.menus(cx).iter().any(|m| m.find_action(command).is_some_and(|a| a.enabled)) => return false,
            _ => match page {
                Page::Status => {
                    if let Some(i) = MOVES.iter().position(|&id| id == command) {
                        self.message(Msg::Board(BoardMsg::MoveTo(board::SECTIONS[i])), cx);
                    } else if command == "board.reader" {
                        if let Some(split) = self.active_split()
                            && !split.gave_way()
                            && split.collapsed()
                        {
                            split.toggle();
                            cx.invalidate();
                        }
                    } else {
                        return false;
                    }
                }
                Page::Fleet => return self.fleet_command(command, cx),
                Page::Bar("Job") => return self.job_command(command, cx),
                Page::Bar("Item") => return self.activity_command(command, cx),
                Page::Ports => self.message(
                    Msg::Ports(match command {
                        "ports.forward" => ports_view::Action::New,
                        "ports.copy" => ports_view::Action::Copy,
                        "ports.open" => ports_view::Action::Open,
                        "ports.stop" => ports_view::Action::Stop,
                        _ => return false,
                    }),
                    cx,
                ),
                Page::Pins => return self.pin_action_command(command, cx),
                Page::Vault => return self.vault_command(command, cx),
                Page::Integrations => return self.integration_command(command, cx),
                Page::Providers => return self.provider_command(command, cx),
                Page::Bar(_) => return false,
            },
        }
        true
    }
}
