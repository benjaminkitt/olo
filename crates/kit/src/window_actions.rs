//! The window tab and Deskbar show the same authoring commands. Ask the
//! exact surface again before sending anything to it. A vanished window
//! never passes its command to a different window in the process.

use crate::{
    Menu,
    commands::{self, Entry, InWindow},
};

const FIRST: [&str; 3] = ["otalk-ask", "otalk-source", "otalk-rules"];
const LAST: [&str; 2] = ["otalk-layers", "otalk-access"];
const CREATE: &str = "otalk-new-app";
const RULE: &str = "otalk-rule:";

#[derive(Clone, Debug)]
pub struct Authoring {
    pid: u32,
    surface: u32,
    app_id: String,
    entries: Vec<Entry>,
}

impl Authoring {
    /// Only the installed app host has this shape. Previews, editors
    /// without an app and permission windows have other names.
    pub fn supports(app_id: &str) -> bool {
        app_id.strip_prefix("olo.otalk.").is_some_and(|key| key.len() == 24 && key.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
    }

    /// An unregistered pilot has a per-profile ID. Use the public
    /// window title in menus. A private window publishes its app name.
    pub fn display_name(title: &str) -> String {
        let title = title.trim();
        if title.is_empty() { "otalk".into() } else { title.replace(['\n', '\r'], " ") }
    }

    /// Query the selected window on a worker. Protected surfaces and
    /// clients that only have process-wide menus offer no actions.
    pub fn read(pid: u32, surface: u32, app_id: &str) -> Option<Self> {
        if !Self::supports(app_id) {
            return None;
        }
        let InWindow::Done(menus) = commands::menus_window(pid, surface) else { return None };
        if menus.app_id != app_id {
            return None;
        }
        Self::from_entries(pid, surface, app_id, &menus.entries)
    }

    /// Use a scoped menu reply already fetched for Close and Quit.
    pub fn from_entries(pid: u32, surface: u32, app_id: &str, entries: &[Entry]) -> Option<Self> {
        if !Self::supports(app_id) || pid == 0 || surface == 0 {
            return None;
        }
        let mut offered = Vec::new();
        for e in entries {
            let cmd = e.command.as_str();
            if !(FIRST.contains(&cmd) || LAST.contains(&cmd) || cmd == CREATE || cmd.strip_prefix(RULE).is_some_and(|s| !s.is_empty())) {
                continue;
            }
            if e.label.trim().is_empty() || e.label.chars().any(char::is_control) || cmd.chars().any(char::is_control) {
                continue;
            }
            offered.push(e.clone());
        }
        if offered.is_empty() {
            return None;
        }
        Some(Self { pid, surface, app_id: app_id.to_owned(), entries: offered })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn surface(&self) -> u32 {
        self.surface
    }
    pub fn can_create(&self) -> bool {
        self.entries.iter().any(|e| e.command == CREATE && e.enabled)
    }

    /// The O menu owns New App. Only changes to this app belong here.
    pub fn append(&self, menu: Menu, window_title: Option<&str>) -> Menu {
        if !self.entries.iter().any(|e| e.command != CREATE) {
            return menu;
        }
        let item = |menu: Menu, entry: &Entry| menu.item(entry.label.clone(), format!("authoring:{}", entry.command)).enabled(entry.enabled).checked(entry.checked);
        let group = |mut menu: Menu, names: &[&str]| {
            for name in names {
                if let Some(entry) = self.entries.iter().find(|e| e.command == *name) {
                    menu = item(menu, entry);
                }
            }
            menu
        };
        let game = self.entries.iter().any(|e| e.command == "otalk-source" && e.path.first().is_some_and(|s| s == "Game"));
        let mut changes = group(Menu::new(if game { "Change Game" } else { "Change App" }), &FIRST);
        let mut rules = Menu::new("Rule for Control");
        // Several controls can refer to the same rule. A menu row
        // identifies the control as well as the shared rule.
        for (i, rule) in self.entries.iter().enumerate().filter(|(_, e)| e.command.starts_with(RULE)) {
            rules = rules.item(rule.label.clone(), format!("authoring:rule:{i}")).enabled(rule.enabled).checked(rule.checked);
        }
        if !rules.items.is_empty() {
            changes = changes.submenu(rules);
            if let Some(title) = window_title.filter(|s| !s.is_empty()) {
                changes = changes.detail(title.to_owned());
            }
        }
        menu.separator().submenu(group(changes, &LAST))
    }

    fn offer(&self, command: &str) -> Option<&Entry> {
        let id = command.strip_prefix("authoring:")?;
        let entry = if let Some(index) = id.strip_prefix("rule:") {
            self.entries.get(index.parse::<usize>().ok()?).filter(|e| e.command.starts_with(RULE))?
        } else {
            self.entries.iter().find(|e| e.command == id && !id.starts_with(RULE))?
        };
        entry.enabled.then_some(entry)
    }

    /// Call from a worker after checking the compositor's window ID.
    /// Do not retry a missing answer. The app may already have acted.
    pub fn invoke(&self, command: &str) -> bool {
        if !olo_xdg::experimental::otalk_enabled() {
            return false;
        }
        let Some(offer) = self.offer(command) else { return false };
        let Some(current) = Self::read(self.pid, self.surface, &self.app_id) else { return false };
        current.entries.contains(offer) && matches!(commands::invoke_window(self.pid, self.surface, &offer.command), InWindow::Done(true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "olo.otalk.0123456789abcdef01234567";
    fn entry(command: &str) -> Entry {
        Entry { path: vec!["Source".into()], label: command.into(), command: command.into(), keys: None, enabled: true, checked: false }
    }

    #[test]
    fn game_authoring_uses_the_same_scoped_actions() {
        let source = Entry { path: vec!["Game".into()], ..entry("otalk-source") };
        let changes = Authoring::from_entries(14, 5, APP, &[source, entry("otalk-ask")]).unwrap();
        let menu = changes.append(Menu::new("Window"), None).entries(APP);
        assert_eq!(menu.entries[0].command, "authoring:otalk-ask");
        assert!(menu.entries.iter().all(|e| e.path.iter().any(|s| s == crate::words::tr("Change Game"))));
    }
    #[test]
    fn two_controls_for_a_rule_recheck_the_chosen_label() {
        crate::test_language::in_language("de", || {
            let mut previous = entry("otalk-rule:hours.week");
            previous.label = "Previous".into();
            let next = Entry { label: "Next".into(), ..previous.clone() };
            let shown = Authoring::from_entries(14, 5, APP, &[previous.clone(), next.clone()]).unwrap();
            let menu = shown.append(Menu::new("Window"), None).entries(APP);
            assert_eq!(menu.entries[1].path, ["Fenster", "App ändern", "Regel für Steuerelement"]);
            assert_eq!((menu.entries[0].label.as_str(), menu.entries[1].label.as_str()), ("Previous", "Next"));
            let first = shown.offer(&menu.entries[0].command).unwrap();
            let second = shown.offer(&menu.entries[1].command).unwrap();
            assert_eq!((first, second), (&previous, &next));
            let current = Authoring::from_entries(14, 5, APP, std::slice::from_ref(&next)).unwrap();
            assert!(!current.entries.contains(first));
            assert!(current.entries.contains(second));
            assert!(shown.offer("authoring:otalk-rule:hours.week").is_none());
        });
    }

    #[test]
    fn only_public_scoped_authoring_commands_reach_the_window_tab() {
        let mut choices = [entry("otalk-new-app"), entry("otalk-layers"), entry("otalk:ordinary"), entry("otalk-rule:week"), entry("otalk-ask"), entry("otalk-rule:"), entry("accept-change")];
        choices[1].enabled = false;
        for id in ["", "olo.tracker", "olo.otalk.new-app", "olo.otalk.preview.0123456789abcdef01234567", "olo.otalk.0123456789abcdef0123456X"] {
            assert!(Authoring::from_entries(14, 5, id, &choices).is_none());
        }
        assert!(Authoring::from_entries(14, 5, APP, &[]).is_none());
        let shown = Authoring::from_entries(14, 5, APP, &choices).unwrap();
        assert!(shown.can_create());
        assert!(!shown.invoke("authoring:otalk-layers"));
        assert!(!shown.invoke("authoring:accept-change"));
        let menu = shown.append(Menu::new("Window"), Some("Week")).entries(APP);
        assert_eq!(menu.entries.iter().map(|e| e.command.as_str()).collect::<Vec<_>>(), ["authoring:otalk-ask", "authoring:rule:2", "authoring:otalk-layers"]);
        let path = ["Window", "Change App", "Rule for Control"].map(crate::words::tr);
        assert_eq!(menu.entries[0].path, path[..2]);
        assert_eq!(menu.entries[1].path, path);
        assert!(!menu.entries[2].enabled);
    }
}
