//! A tab's mute follows the server identity. A different server can
//! reuse a tab ID without inheriting another session's settings.

use crate::{agent::AgentActivity, hub::HostRuntime, settings::otalk::SettingsModel, workspace::Transfer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MutedTab {
    host: String,
    instance: String,
    session: String,
    tab: String,
}

const LIMIT: usize = 512;

pub(crate) fn instance(host: &HostRuntime) -> Option<String> {
    host.capabilities.as_ref().and_then(|c| c.instance_id()).or_else(|| host.server_status.as_ref().map(|s| s.instance_id.clone())).filter(|s| !s.is_empty())
}

impl MutedTab {
    pub fn matches(&self, host: &str, instance: &str, session: &str, tab: &str) -> bool {
        self.host == host && self.instance == instance && self.session == session && self.tab == tab
    }

    pub fn set(list: &mut Vec<Self>, host: &str, instance: &str, session: &str, tab: &str, mute: bool) -> Result<(), &'static str> {
        if [host, instance, session, tab].iter().any(|id| id.is_empty() || id.len() > 512) {
            return Err("The tab has no stable identity.");
        }
        list.retain(|m| !m.matches(host, instance, session, tab));
        if mute {
            if list.len() >= LIMIT {
                return Err("Unmute another tab before muting this one.");
            }
            list.push(Self { host: host.into(), instance: instance.into(), session: session.into(), tab: tab.into() });
        }
        Ok(())
    }

    pub fn transfer(&mut self, instance: &str, moved: &Transfer) -> bool {
        if self.host != moved.host || self.instance != instance || self.session != moved.from || !moved.moved(&self.tab) {
            return false;
        }
        self.session.clone_from(&moved.to);
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Signals {
    pub tab: bool,
    pub badge: bool,
    pub notification: bool,
    pub sound: bool,
}

impl Signals {
    pub(crate) fn alert(&self) -> bool {
        self.sound || self.notification
    }
}

impl SettingsModel {
    /// Count each tab once, including its floating panes. The server may
    /// reuse pane IDs in another session or on another host.
    pub(crate) fn unread_tabs(&self, state: &crate::hub::HubState) -> usize {
        if !self.flag("client.setting.notifications.activity.dock_badge") {
            return 0;
        }
        let mut unread = std::collections::HashSet::new();
        for (key, block) in &state.blocks {
            let pane = block.lock().unwrap_or_else(|e| e.into_inner());
            if pane.unread && !pane.muted && (pane.explicit_unread || self.signals(pane.unread_activity).badge) {
                unread.insert((&key.host_key, &key.session_id, &key.block_id));
            }
        }
        if unread.is_empty() {
            return 0;
        }
        let mut count = 0;
        for (host, state) in &state.hosts {
            for (session, view) in &state.sessions {
                count += view.windows.iter().filter(|tab| tab.all_blocks().any(|b| unread.contains(&(host, session, &b.block_id)))).count();
            }
        }
        count
    }

    fn activity_rule(&self, activity: Option<AgentActivity>) -> Option<&Value> {
        use AgentActivity::*;
        let status = match activity {
            Some(Blocked) => Some("client.setting.notifications.activity.status_blocked"),
            Some(Error) => Some("client.setting.notifications.activity.status_error"),
            Some(Done) => Some("client.setting.notifications.activity.status_done"),
            Some(Working) => Some("client.setting.notifications.activity.status_working"),
            _ => None,
        };
        status.map(|id| self.value(id))
    }

    pub(crate) fn cue(&self, activity: Option<AgentActivity>) -> (&'static str, f32) {
        let sound = self.activity_rule(activity).and_then(|rule| rule["sound_name"].as_str());
        self.preview_cue(sound)
    }

    pub(crate) fn preview_cue(&self, sound: Option<&str>) -> (&'static str, f32) {
        let name = match sound {
            Some("attention") => "message-new-instant",
            Some("warning") => "dialog-warning",
            Some("error") => "dialog-error",
            Some("success") => "complete",
            Some("ready") => "service-login",
            Some("loading") => "device-added",
            _ => "bell",
        };
        (name, self.number("client.setting.notifications.activity.sound_volume"))
    }

    pub(crate) fn signals(&self, activity: Option<AgentActivity>) -> Signals {
        let role = self.activity_rule(activity);
        let enabled = |key: &str| role.and_then(|row| row.get(key)).and_then(Value::as_bool).unwrap_or(true);
        Signals {
            tab: self.flag("client.setting.notifications.activity.tab_activity") && enabled("tabs"),
            badge: self.flag("client.setting.notifications.activity.dock_badge") && enabled("dock_badge"),
            notification: self.flag("client.setting.notifications.activity.system_notifications")
                && enabled("notifications")
                && (role.is_some() || self.flag("client.setting.notifications.macos.terminal_notifications")),
            sound: self.flag("client.setting.notifications.activity.sounds")
                && enabled("sound")
                && self.number("client.setting.notifications.activity.sound_volume") > 0.0
                && (role.is_some() || self.flag("client.setting.notifications.macos.terminal_notifications")),
        }
    }
}

/// Display terminal input as bounded text. OSC contents can include escape
/// characters, line breaks or markup and never become a launch command.
pub(crate) fn terminal_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(512).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{settings::Settings, workspace::Tab};
    use serde_json::json;

    #[test]
    fn transfer_follows_only_the_named_tabs_on_this_server() {
        let mut muted = vec![];
        for instance in ["one", "two"] {
            MutedTab::set(&mut muted, "host", instance, "source", "a", true).unwrap();
        }
        let moved = Transfer { host: "host".into(), from: "source".into(), to: "destination".into(), tabs: vec![Tab { id: "a".into(), blocks: Default::default() }] };
        for tab in &mut muted {
            tab.transfer("one", &moved);
        }
        assert!(muted[0].matches("host", "one", "destination", "a"));
        assert!(muted[1].matches("host", "two", "source", "a"));
        MutedTab::set(&mut muted, "host", "one", "destination", "a", false).unwrap();
        assert_eq!(muted.len(), 1);
        assert!(!muted[0].matches("host", "one", "source", "a"));
    }

    #[test]
    fn a_split_tab_has_one_badge_even_when_two_hosts_reuse_its_ids() {
        use crate::hub::{BlockKey, BlockRuntime, HubState};
        use olo_rex_client::{BlockInfo, LayerView, SessionView, WindowView};
        use olo_rex_vt::TerminalTheme;
        use olo_sync::Mutex;
        use std::{collections::HashMap, sync::Arc};

        let mut state = HubState::test_empty();
        let mut model = SettingsModel::from_native(&Settings::default());
        let key = |host: &str, id: &str| BlockKey { host_key: host.into(), session_id: "work".into(), block_id: id.into() };
        let layer = |ids: &[&str]| LayerView { blocks: ids.iter().map(|id| BlockInfo { block_id: (*id).into(), ..Default::default() }).collect(), ..Default::default() };
        for host in ["one", "two"] {
            let tab = WindowView { window_id: "build".into(), layers: vec![layer(&["a", "b"]), layer(&["float"])], ..Default::default() };
            let session = SessionView { session_id: "work".into(), windows: vec![tab], ..Default::default() };
            state.hosts.insert(host.into(), HostRuntime::test_connected(host, HashMap::from([("work".into(), session)])));
            for id in ["a", "b", "float"] {
                state.blocks.insert(key(host, id), Arc::new(Mutex::new(BlockRuntime::new(40, 12, &TerminalTheme::default()))));
            }
        }
        let mark = |host, pane, unread| state.blocks[&key(host, pane)].lock().unwrap().set_user_unread(unread);
        mark("one", "a", true);
        mark("one", "b", true);
        assert_eq!(model.unread_tabs(&state), 1);
        mark("one", "float", true);
        mark("two", "a", true);
        assert_eq!(model.unread_tabs(&state), 2);
        mark("one", "a", false);
        mark("one", "b", false);
        assert_eq!(model.unread_tabs(&state), 2);
        state.blocks[&key("one", "float")].lock().unwrap().muted = true;
        assert_eq!(model.unread_tabs(&state), 1);
        model.apply("client.setting.notifications.activity.dock_badge", &json!({"value":false})).unwrap();
        assert_eq!(model.unread_tabs(&state), 0);
        model.apply("client.setting.notifications.activity.dock_badge", &json!({"value":true})).unwrap();
        model.apply("client.setting.notifications.activity.status_working", &json!({"dock_badge":false})).unwrap();
        // A new report with no badge cannot hide a deliberate reminder.
        state.blocks[&key("two", "a")].lock().unwrap().marked_unread(Some(AgentActivity::Working));
        assert_eq!(model.unread_tabs(&state), 1);
        mark("two", "a", false);
        assert_eq!(model.unread_tabs(&state), 0);
    }

    #[test]
    fn status_channels_preserve_independent_controls() {
        let mut m = SettingsModel::from_native(&Settings::default());
        let blocked = Some(AgentActivity::Blocked);
        m.apply("client.setting.notifications.activity.sounds", &json!({"value":true})).unwrap();
        m.apply("client.setting.notifications.activity.status_blocked", &json!({"sound":true,"tabs":false,"dock_badge":true})).unwrap();
        assert_eq!(m.signals(blocked), Signals { tab: false, badge: true, notification: true, sound: true });
        m.apply("client.setting.notifications.activity.system_notifications", &json!({"value":false})).unwrap();
        assert!(!m.signals(blocked).notification);
        m.apply("client.setting.notifications.activity.status_blocked", &json!({"sound_name":"warning"})).unwrap();
        m.apply("client.setting.notifications.activity.sound_volume", &json!({"value":0.25})).unwrap();
        assert_eq!(m.cue(blocked), ("dialog-warning", 0.25));
        assert_eq!(m.cue(None), ("bell", 0.25));
        assert!(m.signals(blocked).badge);
        assert!(m.signals(Some(AgentActivity::Error)).tab);
        assert!(m.signals(blocked).alert());
        m.apply("client.setting.notifications.activity.sound_volume", &json!({"value":0.0})).unwrap();
        assert!(!m.signals(blocked).alert());
        assert!(m.signals(blocked).badge);
    }
}
