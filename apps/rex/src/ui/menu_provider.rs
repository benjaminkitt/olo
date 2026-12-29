//! OTalk chooses the menu structure. The workspace supplies the available
//! commands and resolves each choice when the kit asks for the menus.

use super::{
    BarBehavior, BlockKey, Menu, RexWindow, SidebarMode, app, far_host,
    files::{DOWNLOAD, FileMenu, UPLOAD_FOLDER},
    managed_host, selected_block, the_hub,
};
use crate::settings::{TEXT_SIZE, TEXT_SIZES};
use olo_kit::{MenuItem, words};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceMenu {
    pub title: String,
    pub role: MenuRole,
    pub items: Vec<MenuEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuRole {
    /// The kit adds About, Preferences and Keyboard Shortcuts.
    Application,
    Standard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    Item { label: String, command: String },
    Separator,
    List(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Tabs,
    Focus,
    Files,
    Audio,
}

impl Source {
    fn named(name: &str) -> Option<Self> {
        match name {
            "tabs" => Some(Self::Tabs),
            "focus" => Some(Self::Focus),
            "files" => Some(Self::Files),
            "audio" => Some(Self::Audio),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Command {
    enabled: bool,
    checked: bool,
    required_label: Option<&'static str>,
}

impl Command {
    fn enabled(enabled: bool) -> Self {
        Self { enabled, checked: false, required_label: None }
    }

    fn checked(self, checked: bool) -> Self {
        Self { checked, ..self }
    }

    // A source edit must not disguise a password paste, a destructive
    // command or a change to what a host or agent may do.
    fn named(self, label: &'static str) -> Self {
        Self { required_label: Some(label), ..self }
    }
}

#[derive(Default)]
struct Catalog {
    session: bool,
    tabs: Vec<String>,
    active: Option<usize>,
    pane: bool,
    panes: usize,
    zoomed: bool,
    broadcast: bool,
    selected: bool,
    copying: bool,
    found: bool,
    sidebar: bool,
    mode: SidebarMode,
    headers: bool,
    idle: bool,
    activity_window: bool,
    follow: Option<bool>,
    text_size: f32,
    back: bool,
    forward: bool,
    remote: bool,
    managed: bool,
    files: bool,
    tracker: bool,
    keep_going: bool,
    auto_approve: bool,
}

impl Catalog {
    fn current(workspace: &mut RexWindow) -> Self {
        let hub = the_hub();
        // Use one session revision for the names, selection and pane checks.
        let location = workspace.resolve_active_session();
        let session = location.as_ref().map(|(_, s)| s);
        let window = session.and_then(|s| s.active_window().or_else(|| s.windows.first()));
        let active = session.and_then(|s| s.active_window_id.as_ref().and_then(|id| s.windows.iter().position(|w| &w.window_id == id)));
        let focused = location.as_ref().and_then(|(host, s)| {
            if workspace.active_screen.is_some() || workspace.elsewhere(s).is_some() {
                return None;
            }
            Some(BlockKey { host_key: host.clone(), session_id: s.session_id.clone(), block_id: selected_block(s)?.to_owned() })
        });
        let mut catalog = Self {
            activity_window: workspace.can_open_activity(),
            session: session.is_some(),
            active,
            pane: focused.is_some(),
            sidebar: workspace.side_pane.showing(),
            follow: crate::activity_watch::active_transcript().map(|t| t.lock().unwrap_or_else(|e| e.into_inner()).follow),
            back: workspace.can_go(-1),
            forward: workspace.can_go(1),
            remote: far_host(hub, &workspace.active_host),
            managed: managed_host(hub, &workspace.active_host).is_some(),
            tracker: focused.is_some() && hub.tracker_pin(&workspace.active_host).is_some(),
            ..Self::default()
        };
        if let (Some((host, session)), Some(window)) = (&location, window) {
            let key = (host.clone(), session.session_id.clone(), window.window_id.clone());
            catalog.broadcast = app().broadcast_windows.contains(&key);
            if workspace.active_screen.is_none() {
                catalog.panes = window.all_blocks().count();
                catalog.zoomed = crate::workspace::zoomed(window);
            }
        }
        let block = {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let settings = &state.settings;
            catalog.mode = settings.sidebar_mode;
            catalog.headers = settings.pane_header_behavior == BarBehavior::Always;
            catalog.idle = settings.activity_include_idle;
            catalog.text_size = settings.font_size;
            if let Some((host, session)) = &location {
                catalog.tabs = crate::hub::session_tab_names(&state, host, session);
            }
            focused.as_ref().and_then(|key| state.blocks.get(key).cloned())
        };
        if let Some(key) = &focused {
            let help = hub.help(key);
            catalog.auto_approve = help.auto_approve;
            if let Some(block) = block {
                let pane = block.lock().unwrap_or_else(|e| e.into_inner());
                catalog.selected = pane.terminal.has_selection();
                catalog.copying = pane.copy_mode.is_some();
                catalog.found = pane.search.total_matches() > 0;
                catalog.keep_going = help.keep_going;
            }
        }
        let file_key = focused.as_ref().filter(|_| workspace.terminals_shown.get() && workspace.overlay.is_none());
        workspace.file_menu.refresh(file_key, catalog.selected);
        catalog.files = file_key.is_some();
        catalog
    }

    fn command(&self, id: &str) -> Option<Command> {
        let always = Command::enabled(true);
        let pane = Command::enabled(self.pane);
        let remote = Command::enabled(self.remote);
        let tab = Command::enabled(!self.tabs.is_empty());
        Some(match id {
            "client.palette.toggle" | "client.onboarding" | "app.new_window" | "session.new" | "window.new" | "agent.jump_next_blocked" => always,
            "client.quick_terminal.toggle" => always.named("Show or Hide Quick Terminal"),
            "session.rename" => Command::enabled(self.session),
            "window.rename" => tab,
            "window.close" => tab.named("Close Tab"),
            "close" => always.named("Close Window"),
            "quit" => always.named("Quit"),
            "window.next" | "window.previous" => Command::enabled(self.tabs.len() > 1),
            "window.move_left" => Command::enabled(self.active.is_some_and(|i| i > 0)),
            "window.move_right" => Command::enabled(self.active.is_some_and(|i| i + 1 < self.tabs.len())),
            "back" => Command::enabled(self.back),
            "forward" => Command::enabled(self.forward),
            "app.toggle_sidebar" => always.checked(self.sidebar),
            "client.sidebar.filter.focus" => always,
            "panes.headers" => always.checked(self.headers),
            "activity.include_idle" => always.checked(self.idle),
            "activity.follow_live" => Command::enabled(self.follow.is_some()).checked(self.follow == Some(true)),
            "app.view_sessions" => always.checked(self.mode == SidebarMode::Sessions),
            "app.view_activity" => always.checked(self.mode == SidebarMode::Activity),
            "activity.window" => Command::enabled(self.activity_window),
            "terminal.font_increase" => Command::enabled(self.text_size < TEXT_SIZES.1),
            "terminal.font_decrease" => Command::enabled(self.text_size > TEXT_SIZES.0),
            "terminal.font_reset" => Command::enabled(self.text_size != TEXT_SIZE),
            "terminal.copy" => Command::enabled(self.selected).named("Copy"),
            "pane.link.copy" => pane.named("Copy Pane Link"),
            "terminal.paste" => pane.named("Paste"),
            "olo.passwords.fill" => pane.named("Paste Password…"),
            "terminal.select_all" | "terminal.select_output" | "terminal.find" => pane,
            "terminal.find_next" | "terminal.find_previous" => Command::enabled(self.found),
            "terminal.copy_mode" => pane.checked(self.copying),
            "terminal.export_text" => pane.named("Copy Screen as Text"),
            "terminal.export_html" => pane.named("Copy Screen as HTML"),
            "terminal.clear_scrollback" => pane.named("Clear Scrollback"),
            "terminal.reset" => pane.named("Reset Terminal"),
            "pane.split_right" | "pane.split_down" | "pane.split_best_fit" | "pane.arrange" | "layer.new_floating" => pane,
            "pane.zoom_toggle" => Command::enabled(self.zoomed || self.panes > 1).checked(self.zoomed),
            "pane.broadcast_toggle" => Command::enabled(self.pane && (self.panes > 1 || self.broadcast)).checked(self.broadcast).named("Type in All Panes"),
            "pane.close" => pane.named("Close Pane"),
            UPLOAD_FOLDER => Command::enabled(self.files).named("Upload Folder…"),
            DOWNLOAD => Command::enabled(self.files).named("Download Selection…"),
            "files.quick_look" => Command::enabled(self.files).named("Quick Look"),
            "files.open_in_tracker" => Command::enabled(self.tracker).named(olo_kit_base::tracker::LABEL),
            "rex.routes" => always.named("Routes and Forwards…"),
            "app.pair_device" => always.named("Pair a Device…"),
            "client.permissions" => always.named("Permissions…"),
            "app.add_host" => always.named("Add Host…"),
            "app.hosts" => always.named("Hosts and Ports…"),
            "host.manage" => remote.named("Manage Host…"),
            "host.move" => remote.named("Move to Another Host…"),
            "host.account" => remote.named("Set Up This Host’s Account…"),
            "host.server" => Command::enabled(self.managed).named("Manage Rex Server…"),
            "app.reload_config" => always.named("Reload Server Configuration"),
            "rex.remote-access" => always.named("Remote Access…"),
            "app.diagnostics" => always.named("Diagnostics…"),
            "agent.mark_all_read" => always.named("Mark All as Read"),
            "agent.keep_going_toggle" => pane.checked(self.keep_going).named("Keep It Going"),
            "agent.auto_approve_toggle" => pane.checked(self.auto_approve).named("Auto Approve"),
            "olo.install_remote_skill" => pane.named("Install Olo’s Skill for Agents"),
            _ => return None,
        })
    }

    fn item(&self, menu: Menu, label: &str, id: &str, files: &FileMenu) -> Menu {
        let Some(state) = self.command(id) else { return menu };
        if !valid_label(label) {
            return menu;
        }
        let label = match state.required_label {
            Some(expected) if label == expected || words::of_text(expected).as_ref() == label => expected,
            Some(_) => return menu,
            None => label,
        };
        let caption = words::of_text(label);
        let item = match id {
            "client.quick_terminal.toggle" => {
                let item = menu.item(caption, id.to_owned());
                match super::quick_terminal::layout::shortcut().filter(|keys| !keys.is_empty()) {
                    Some(keys) => item.keys(keys),
                    None => item,
                }
            }
            "back" => menu.item(caption, "back").key("["),
            "forward" => menu.item(caption, "forward").key("]"),
            // Only the live file picker can issue a route tied to the current selection.
            UPLOAD_FOLDER | DOWNLOAD => {
                let key = if id == UPLOAD_FOLDER { UPLOAD_FOLDER } else { DOWNLOAD };
                let Some(route) = files.transfer(key).filter(|_| state.enabled) else { return menu };
                menu.item(caption, route).keyed_as(key)
            }
            "files.quick_look" => return menu.item(caption, files.quick_look()).english(label.to_owned()).keyed_as("files.quick_look").enabled(state.enabled && files.can_preview()),
            _ => menu.item(caption, id.to_owned()),
        };
        item.english(label.to_owned()).enabled(state.enabled).checked(state.checked)
    }

    fn tabs(&self, mut menu: Menu) -> Menu {
        for (index, name) in self.tabs.iter().enumerate() {
            menu = menu.item(name.clone(), format!("window.select_{}", index + 1)).checked(index == self.active.unwrap_or(0));
        }
        menu
    }

    fn focus(&self) -> Menu {
        let multiple = self.panes > 1;
        let mut focus = Menu::new("Focus");
        for (label, route) in [("Left", "pane.focus_left"), ("Right", "pane.focus_right"), ("Up", "pane.focus_up"), ("Down", "pane.focus_down")] {
            focus = focus.item(label, route).enabled(multiple);
        }
        if multiple {
            focus = focus.separator().item("Focus Next Pane", "pane.focus_next").item("Focus Previous Pane", "pane.focus_previous");
        }
        focus
    }
}

fn valid_label(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(char::is_control)
}

pub(super) fn compile(workspace: &mut RexWindow, menus: &[WorkspaceMenu]) -> Vec<Menu> {
    if menus.is_empty() {
        return Vec::new();
    }
    let catalog = Catalog::current(workspace);
    let mut bar = build(menus, &catalog, &workspace.file_menu, |menu| workspace.with_audio(menu));
    app().keymap.apply_desktop(&mut bar);
    bar
}

fn build(menus: &[WorkspaceMenu], catalog: &Catalog, files: &FileMenu, audio: impl Fn(Menu) -> Menu) -> Vec<Menu> {
    let mut bar = Vec::with_capacity(menus.len());
    let mut application = false;
    let mut lists = Vec::new();
    for spec in menus {
        if !valid_label(&spec.title) {
            continue;
        }
        let mut menu = Menu::new(words::of_text(&spec.title));
        if spec.role == MenuRole::Application && !application {
            application = true;
            menu = menu.app_items(Some("rex"));
        }
        for entry in &spec.items {
            menu = match entry {
                MenuEntry::Item { label, command } => catalog.item(menu, label, command, files),
                MenuEntry::Separator if matches!(menu.items.last(), None | Some(MenuItem::Separator)) => continue,
                MenuEntry::Separator => menu.separator(),
                MenuEntry::List(name) => {
                    let Some(source) = Source::named(name) else { continue };
                    // Repeating a list in a loop must not multiply a session's tabs.
                    if lists.contains(&source) {
                        continue;
                    }
                    lists.push(source);
                    match source {
                        Source::Tabs => catalog.tabs(menu),
                        Source::Focus => menu.submenu(catalog.focus()),
                        Source::Audio => audio(menu),
                        Source::Files => menu.submenu(files.submenu()).enabled(catalog.files),
                    }
                }
            };
        }
        if matches!(menu.items.last(), Some(MenuItem::Separator)) {
            menu.items.pop();
        }
        if !menu.items.is_empty() {
            bar.push(menu);
        }
    }
    bar
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, command: &str) -> MenuEntry {
        MenuEntry::Item { label: label.into(), command: command.into() }
    }

    fn action(menu: &Menu, index: usize) -> &olo_kit::menu::Action {
        let MenuItem::Action(action) = &menu.items[index] else { panic!("missing command at {index}") };
        action
    }

    #[test]
    fn quick_terminal_is_a_local_command_with_a_fixed_label_and_no_menu_accelerator() {
        let name = "client.quick_terminal.toggle";
        let spec = WorkspaceMenu { title: "Window".into(), role: MenuRole::Standard, items: vec![item("About", name), item("Show or Hide Quick Terminal", name)] };
        let menus = build(&[spec], &Catalog::default(), &FileMenu::default(), |m| m);
        assert_eq!(menus.len(), 1);
        assert_eq!(menus[0].items.len(), 1);
        let row = action(&menus[0], 0);
        assert_eq!(row.command, name);
        assert!(row.enabled && row.shortcut.is_none());
    }

    #[test]
    fn opening_a_window_is_independent_of_selecting_the_activity_sidebar() {
        let mut catalog = Catalog { mode: SidebarMode::Activity, ..Default::default() };
        assert!(catalog.command("app.view_activity").unwrap().checked);
        assert!(!catalog.command("activity.window").unwrap().enabled);
        catalog.activity_window = true;
        let separate = catalog.command("activity.window").unwrap();
        assert!(separate.enabled && !separate.checked);
    }

    #[test]
    fn the_document_controls_order_and_labels_but_cannot_forge_a_provider_command() {
        let spec = WorkspaceMenu {
            title: "My Tools".into(),
            role: MenuRole::Standard,
            items: vec![
                MenuEntry::Separator,
                item("Locate text", "terminal.find"),
                item("Read a file", "files.menu.0:pane.insert_file"),
                item("Upload Folder…", UPLOAD_FOLDER),
                item("Download Selection…", DOWNLOAD),
                item("Visit a tab", "window.select_1"),
                item("Start", "audio.mic.choose"),
                MenuEntry::Separator,
                item("Help", "olo.passwords.fill"),
                item("Help", "pane.broadcast_toggle"),
                item("Help", "agent.auto_approve_toggle"),
                item("Help", "olo.install_remote_skill"),
                item("Help", "app.reload_config"),
                MenuEntry::List("unknown".into()),
                MenuEntry::Separator,
                item("Paste Password…", "olo.passwords.fill"),
                item("Visit the previous pane", "back"),
                MenuEntry::Separator,
            ],
        };
        let bar = build(&[spec], &Catalog { pane: true, ..Default::default() }, &FileMenu::default(), |m| m);
        assert_eq!(bar.len(), 1);
        let menu = &bar[0];
        assert_eq!(menu.title, "My Tools");
        assert_eq!(menu.items.len(), 4);
        assert_eq!(action(menu, 0).english, "Locate text");
        assert_eq!(action(menu, 0).command, "terminal.find");
        assert!(matches!(menu.items[1], MenuItem::Separator));
        assert_eq!(action(menu, 2).command, "olo.passwords.fill");
        assert!(action(menu, 2).enabled);
        assert!(action(menu, 3).shortcut.is_some());
        assert!(!action(menu, 3).enabled);
    }

    #[test]
    fn reopening_a_menu_uses_the_current_tabs_focus_and_checks() {
        let menus = [WorkspaceMenu {
            title: "Work".into(),
            role: MenuRole::Standard,
            items: vec![
                item("Move left", "window.move_left"),
                item("Zoom", "pane.zoom_toggle"),
                item("Quick Look", "files.quick_look"),
                MenuEntry::List("focus".into()),
                MenuEntry::List("tabs".into()),
                MenuEntry::List("tabs".into()),
            ],
        }];
        let render = |state: &Catalog| build(&menus, state, &FileMenu::default(), |m| m).remove(0);
        let mut catalog = Catalog { tabs: vec!["Inbox".into()], active: Some(0), ..Default::default() };
        let first = render(&catalog);
        assert_eq!(first.items.len(), 5);
        assert!(!action(&first, 0).enabled);
        assert!(!action(&first, 1).enabled);
        assert_eq!(action(&first, 2).command, "files.menu.0:files.quick_look");
        assert_eq!(action(&first, 2).keyed_as, Some("files.quick_look"));
        assert!(!action(&first, 2).enabled);
        assert!(matches!(&first.items[3], MenuItem::Submenu(m) if m.items.len() == 4 && !action(m, 0).enabled));
        assert!(action(&first, 4).checked);

        catalog.tabs.push("Server".into());
        catalog.active = Some(1);
        catalog.panes = 2;
        catalog.zoomed = true;
        let next = render(&catalog);
        assert_eq!(next.items.len(), 6);
        assert!(action(&next, 0).enabled && action(&next, 1).checked);
        assert!(matches!(&next.items[3], MenuItem::Submenu(m) if action(m, 0).enabled && action(m, 6).command == "pane.focus_previous"));
        assert!(!action(&next, 4).checked);
        assert_eq!(action(&next, 5).command, "window.select_2");
        assert_eq!(action(&next, 5).label, "Server");
        assert!(action(&next, 5).checked);
    }
}
