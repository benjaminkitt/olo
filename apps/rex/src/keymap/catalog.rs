//! The same declarations supply shortcut names, action descriptions and
//! the argument contracts checked before dispatch.

use std::{collections::HashMap, sync::LazyLock};

use olo_rex_client::KeymapAction;
use serde::Serialize;
use serde_json::{Value, json};

use super::bridge_catalog;
use crate::settings::otalk;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Application,
    Window,
    Host,
    Session,
    Tab,
    Pane,
    Terminal,
    CopyMode,
    Picker,
    Prefix,
    Key,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    LocalOnly,
    RemoteControl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultKind {
    Done,
    Provider,
    Setting,
    Interactive,
}

#[derive(Debug, Serialize)]
pub struct CommandSpec {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub provider: &'static str,
    pub title: &'static str,
    pub category: &'static str,
    pub keywords: &'static [&'static str],
    #[serde(rename = "args")]
    pub args_schema: Option<Value>,
    pub scope: Scope,
    pub permission: Permission,
    pub result: ResultKind,
    pub repeats: bool,
    pub palette: bool,
    pub supported: bool,
    pub minimum_revision: u32,
}

fn command(id: &'static str, title: &'static str, category: &'static str, scope: Scope) -> CommandSpec {
    CommandSpec {
        id,
        title,
        category,
        scope,
        provider: id,
        aliases: &[],
        keywords: &[],
        args_schema: None,
        permission: Permission::LocalOnly,
        result: ResultKind::Done,
        repeats: false,
        palette: true,
        supported: true,
        minimum_revision: 0,
    }
}

impl CommandSpec {
    fn since(mut self, revision: u32) -> Self {
        self.minimum_revision = revision;
        self
    }

    pub fn supports_revision(&self, revision: u32) -> bool {
        self.supported && revision >= self.minimum_revision
    }

    pub fn supports_connection(&self, control: Option<&olo_rex_client::ControlClient>) -> bool {
        if self.minimum_revision == 0 {
            return self.supported;
        }
        let Some(control) = control.filter(|c| self.supports_revision(c.api_revision())) else { return false };
        match self.id {
            "session.undo_close" => control.supports("client.undo_close"),
            "client.tab.move_to_previous_session" | "client.tab.move_to_next_session" => control.supports("session.transfer_window"),
            "pane.move_to_new_tab" => ["session.new_window", "session.move_block", "block.method", "block.close"].iter().all(|m| control.supports(m)),
            _ => true,
        }
    }

    fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self.provider = aliases[0];
        self
    }

    fn via(mut self, provider: &'static str) -> Self {
        self.provider = provider;
        self
    }

    fn keywords(mut self, keywords: &'static [&'static str]) -> Self {
        self.keywords = keywords;
        self
    }

    fn arguments(mut self, properties: Value, required: &[&str]) -> Self {
        let mut schema = json!({"type":"object","properties":properties,"additionalProperties":false});
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        self.args_schema = Some(schema);
        self.palette &= required.is_empty();
        self
    }

    fn hidden(mut self) -> Self {
        self.palette = false;
        self
    }

    fn repeating(mut self) -> Self {
        self.repeats = true;
        self
    }

    fn remote(mut self) -> Self {
        self.permission = Permission::RemoteControl;
        self
    }

    fn remote_in_alternate(self) -> Self {
        if crate::alternate::profile().is_some() { self.remote() } else { self }
    }

    fn returns_value(mut self) -> Self {
        self.result = ResultKind::Provider;
        self
    }

    fn hosted_result(self) -> Self {
        if crate::alternate::profile().is_some() { self.returns_value() } else { self.interactive() }
    }

    fn interactive(mut self) -> Self {
        self.result = ResultKind::Interactive;
        self
    }

    pub fn automatable(&self) -> bool {
        self.supported && self.result != ResultKind::Interactive
    }

    fn alternate(mut self) -> Self {
        if crate::alternate::profile().is_none() {
            self = self.unavailable();
        }
        self
    }

    fn unavailable(mut self) -> Self {
        self.supported = false;
        self.palette = false;
        self
    }
}

struct Catalog {
    commands: Vec<CommandSpec>,
    names: HashMap<&'static str, usize>,
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    let mut commands = definitions();
    for setting in otalk::SETTINGS {
        let mut definition = command(setting.id, setting.title, setting.group, Scope::Application);
        definition.args_schema = otalk::spec(setting.id);
        definition.result = ResultKind::Setting;
        definition.supported = crate::alternate::profile().is_some() && definition.args_schema.is_some() && otalk::supported(setting.id);
        definition.palette = definition.supported && definition.args_schema.as_ref().is_some_and(|s| s["required"].as_array().is_none_or(Vec::is_empty) && s.get("minProperties").is_none());
        commands.push(definition);
    }
    let mut names = HashMap::new();
    for (index, definition) in commands.iter().enumerate() {
        for id in std::iter::once(definition.id).chain(definition.aliases.iter().copied()) {
            assert!(names.insert(id, index).is_none(), "duplicate Rex action {id}");
        }
    }
    Catalog { commands, names }
});

pub fn action_catalog() -> &'static [CommandSpec] {
    &CATALOG.commands
}

pub fn action_spec(id: &str) -> Option<&'static CommandSpec> {
    // Menus number every tab. Only the first nine have named default shortcuts.
    let name = match id.strip_prefix("window.select_") {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => "client.tab.goto",
        _ => id,
    };
    CATALOG.names.get(name).map(|&i| &CATALOG.commands[i])
}

/// A local shortcut may name a legacy alias even when it isn't available
/// to another client. The hub checks the UI grant and permission at use.
pub fn register_actions_for(revision: u32) -> Vec<KeymapAction> {
    let mut actions = Vec::new();
    for spec in action_catalog().iter().filter(|spec| spec.supports_revision(revision)) {
        for id in std::iter::once(spec.id).chain(spec.aliases.iter().copied()) {
            let alias = id != spec.id;
            let mut args = if alias && id.starts_with("window.select_") { None } else { spec.args_schema.clone() };
            // Existing init.lua files use mode. Both names reach the same
            // decoder, which rejects a request that gives different names.
            if id == "client.mode.enter"
                && let Some(Value::Object(schema)) = &mut args
            {
                schema.remove("required");
                schema.insert("anyOf".into(), json!([{"required":["name"]},{"required":["mode"]}]));
                schema.get_mut("properties").unwrap()["mode"] = json!({"type":"string"});
            }
            actions.push(KeymapAction {
                name: id.to_owned(),
                kind: Some("client".into()),
                title: Some(spec.title.to_owned()),
                category: Some(spec.category.to_owned()),
                keywords: (!spec.keywords.is_empty()).then(|| spec.keywords.join(" ")),
                args,
                repeats: Some(spec.repeats),
                source: Some("olo-rex".into()),
                no_palette: revision >= 75 && (alias || !spec.palette),
                ..Default::default()
            });
        }
    }
    actions.extend(bridge_catalog().into_iter().map(|entry| KeymapAction {
        name: entry.id.to_owned(),
        kind: Some("client".into()),
        title: Some(entry.title.to_owned()),
        category: Some(entry.category.to_owned()),
        keywords: Some(entry.keywords.join(" ")),
        args: entry.args_schema,
        source: Some("olo-rex".into()),
        no_palette: revision >= 75,
        ..Default::default()
    }));
    // Other desktops can report input on a shared question. This
    // action has no workspace command, shortcut or palette entry.
    actions.push(KeymapAction {
        name: crate::hub::client::INPUT_NOTICE.into(),
        kind: Some("client".into()),
        source: Some("olo-rex".into()),
        no_palette: revision >= 75,
        args: Some(json!({"type":"object", "additionalProperties":false,
            "required":["question","pid"], "properties":{"question":{"type":"string"},"pid":{"type":"integer"}}})),
        ..Default::default()
    });
    actions
}

fn definitions() -> Vec<CommandSpec> {
    use Scope::*;
    vec![
        // Window
        command("client.window.new", "New Window", "Window", Application).aliases(&["app.new_window"]).keywords(&["window", "open"]).returns_value(),
        command("client.window.close", "Close Window", "Window", Window).aliases(&["app.close_window"]).keywords(&["window", "close"]),
        command("client.window.fullscreen.toggle", "Toggle Full Screen", "Window", Window).returns_value(),
        command("client.close", "Close", "Window", Window),
        // App
        command("client.palette.toggle", "Open Command Palette", "App", Window),
        command("client.settings", "Olo Rex Client Preferences…", "General", Application).aliases(&["app.settings"]).keywords(&["settings", "hosts", "permissions", "notifications", "keep it going", "nudge", "text size", "colors", "tabs"]),
        command("client.diagnostics", "Rex Diagnostics…", "Diagnostics", Application).aliases(&["app.diagnostics"]).keywords(&["debug", "server", "status", "version"]),
        command("client.onboarding", "Get Started…", "App", Application).alternate().returns_value(),
        command("client.permissions", if crate::alternate::profile().is_some() { "Permissions…" } else { "Host Permissions…" }, "App", Host)
            .keywords(&["permissions", "grants", "device access", "sound", "notifications"]),
        command("client.visibility.toggle", "Show or Hide Olo Rex Client", "App", Application).returns_value(),
        command("client.quick_terminal.toggle", "Show or Hide Quick Terminal", "App", Application).alternate(),
        command("client.version.copy", "Copy Version", "App", Application),
        command("client.debug.copy", "Copy Diagnostics", "App", Application),
        command("client.pair_device", "Remote Access…", "Network", Host).aliases(&["app.pair_device"]).keywords(&["pair", "device", "phone", "qr", "tailscale"]),
        command("client.update.accept", "Review Update…", "App", Application).returns_value(),
        command("client.update.accept_when_idle", "Review Update When Idle…", "App", Application).returns_value(),
        command("client.update.check", "Check for Updates…", "App", Application).returns_value(),
        command("client.update.status", "Show Update Status", "App", Application).returns_value(),
        command("client.update.install", "Review Installation…", "App", Application).returns_value(),
        command("client.update.set_automation", "Set Automatic Updates", "App", Application).arguments(json!({"level":{"type":"string","enum":["notify","download","install"]}}), &["level"]).unavailable(),
        command("client.update.set_channel", "Choose Update Channel", "App", Application).arguments(json!({"channel":{"type":"string","enum":["stable","preview","snapshot"]}}), &["channel"]).unavailable(),
        command("client.notice.dismiss", "Dismiss Notice", "App", Window).remote(),
        command("client.shortcuts.edit", "Keyboard Shortcuts…", "App", Application),
        command("client.agents.setup", "Set Up Coding Agents…", "App", Application).alternate().returns_value(),
        command("client.server.restart", "Restart Rex Server…", "App", Application).alternate().returns_value(),
        command("client.url.open", "Open URL", "App", Pane).arguments(json!({"url":{"type":"string"}}), &["url"]).remote().returns_value(),
        // Session
        command("session.new", "New Session", "Session", Host).keywords(&["create", "workspace", "session"]).hosted_result(),
        command("session.new.on_host", "New Session on Host…", "Session", Window).alternate().returns_value(),
        command("session.switch", "Switch Sessions…", "Session", Window).alternate().returns_value(),
        command("session.select", "Go to Session", "Session", Window).arguments(json!({"session_id":{"type":"string"},"window_id":{"type":"string"}}), &["session_id"]).returns_value().remote_in_alternate(),
        command("session.next", "Next Session", "Session", Session).returns_value().remote_in_alternate(),
        command("session.previous", "Previous Session", "Session", Session).returns_value().remote_in_alternate(),
        command("session.rename", "Rename Session…", "Session", Session).keywords(&["name", "label"]).hosted_result(),
        command("session.close", "Close Session", "Session", Session).keywords(&["kill", "delete"]),
        command("session.undo_close", "Undo Close", "Session", Window).returns_value().since(20),
        command("session.refresh", "Refresh Sessions", "Session", Host).alternate().returns_value(),
        command("session.collapse", "Collapse Session", "Session", Session).arguments(json!({"session_id":{"type":"string"}}), &[]).alternate().returns_value(),
        command("session.expand", "Expand Session", "Session", Session).arguments(json!({"session_id":{"type":"string"}}), &[]).alternate().returns_value(),
        command("session.collapse_others", "Collapse Other Sessions", "Session", Session).arguments(json!({"session_id":{"type":"string"}}), &[]).alternate().returns_value(),
        // Host
        command("client.host.switch", "Switch Hosts…", "Host", Host).alternate().returns_value(),
        command("client.host.add", "Add Host…", "App", Application).aliases(&["app.add_host"]).keywords(&["remote", "ssh", "server", "connect"]).hosted_result(),
        command("client.host.remove", "Remove Host…", "Host", Host).alternate().returns_value(),
        command("client.host.disconnect", "Disconnect from Host…", "Host", Host).arguments(json!({"host":{"type":"string"}}), &[]).alternate().returns_value(),
        command("client.host.connect", "Connect to Host…", "Host", Host).arguments(json!({"host":{"type":"string"}}), &[]).alternate().returns_value(),
        command("client.host.forward_port", "Forward a Port…", "Host", Host).alternate().returns_value(),
        command("client.host.close_port_forward", "Stop Forwarding a Port…", "Host", Host).alternate().returns_value(),
        // Tab
        command("client.tab.new", "New Tab", "Tab", Window).aliases(&["window.new"]).keywords(&["window", "tab", "shell"]).hosted_result(),
        command("client.tab.close", "Close Tab", "Tab", Tab).aliases(&["window.close"]).keywords(&["close", "tab"]),
        command("client.tab.close_others", "Close Other Tabs…", "Tab", Tab),
        command("client.tab.rename", "Rename Tab…", "Tab", Tab).aliases(&["window.rename"]).keywords(&["name", "title", "label"]).hosted_result(),
        command("client.tab.next", "Next Tab", "Tab", Tab).aliases(&["window.next"]).keywords(&["right"]).repeating().returns_value().remote_in_alternate(),
        command("client.tab.previous", "Previous Tab", "Tab", Tab).aliases(&["window.previous"]).keywords(&["left"]).repeating().returns_value().remote_in_alternate(),
        command("client.tab.goto", "Go to Tab", "Tab", Tab).aliases(&["window.select_1", "window.select_2", "window.select_3", "window.select_4", "window.select_5", "window.select_6", "window.select_7", "window.select_8", "window.select_9"]).via("client.tab.goto").arguments(json!({"index":{"type":"integer"}}), &["index"]).returns_value().remote_in_alternate(),
        command("client.tab.move", "Move Tab", "Tab", Tab).arguments(json!({"direction":{"type":"string","enum":["backward","forward"]}}), &["direction"]).returns_value().remote_in_alternate(),
        command("client.tab.move.backward", "Move Tab Left", "Tab", Tab).aliases(&["window.move_left"]).via("client.tab.move").keywords(&["order", "reorder"]).returns_value().remote_in_alternate(),
        command("client.tab.move.forward", "Move Tab Right", "Tab", Tab).aliases(&["window.move_right"]).via("client.tab.move").keywords(&["order", "reorder"]).returns_value().remote_in_alternate(),
        command("client.tab.move_to_new_window", "Move Tab to New Window", "Tab", Tab).alternate(),
        command("client.tab.move_to_previous_session", "Move Tab to Previous Session", "Tab", Tab).returns_value().since(22),
        command("client.tab.move_to_next_session", "Move Tab to Next Session", "Tab", Tab).returns_value().since(22),
        command("client.tab.mute", "Mute Tab", "Tab", Tab).arguments(json!({"muted":{"type":"boolean"},"window_id":{"type":"string"}}), &[]).alternate().remote().returns_value(),
        command("client.tab.unread", "Mark Tab Unread", "Tab", Tab).arguments(json!({"block_id":{"type":"string"},"unread":{"type":"boolean"},"window_id":{"type":"string"}}), &[]).alternate().remote().returns_value(),
        // Pane
        command("pane.split", "Split Pane", "Pane", Pane).arguments(json!({"direction":{"type":"string","enum":["right","down","left","up","auto"]}}), &["direction"]).returns_value(),
        command("pane.split.left", "Split Left", "Pane", Pane).via("pane.split").returns_value(),
        command("pane.split.right", "Split Right", "Pane", Pane).aliases(&["pane.split_right"]).via("pane.split").keywords(&["vertical", "divide", "horizontal"]).returns_value(),
        command("pane.split.up", "Split Up", "Pane", Pane).via("pane.split").returns_value(),
        command("pane.split.down", "Split Down", "Pane", Pane).aliases(&["pane.split_down"]).via("pane.split").keywords(&["horizontal", "divide", "below"]).returns_value(),
        command("pane.split.auto", "Split Best Fit", "Pane", Pane).aliases(&["pane.split_best_fit"]).via("pane.split").keywords(&["auto", "smart", "split"]).returns_value(),
        command("pane.focus", "Focus Pane", "Pane", Pane).arguments(json!({"direction":{"type":"string","enum":["left","right","up","down"]},"wrap":{"type":"boolean"}}), &["direction"]).repeating().returns_value().remote_in_alternate(),
        command("pane.focus.left", "Focus Pane Left", "Pane", Pane).aliases(&["pane.focus_left"]).via("pane.focus").keywords(&["navigate", "left"]).repeating().returns_value().remote_in_alternate(),
        command("pane.focus.right", "Focus Pane Right", "Pane", Pane).aliases(&["pane.focus_right"]).via("pane.focus").keywords(&["navigate", "right"]).repeating().returns_value().remote_in_alternate(),
        command("pane.focus.up", "Focus Pane Up", "Pane", Pane).aliases(&["pane.focus_up"]).via("pane.focus").keywords(&["navigate", "up"]).repeating().returns_value().remote_in_alternate(),
        command("pane.focus.down", "Focus Pane Down", "Pane", Pane).aliases(&["pane.focus_down"]).via("pane.focus").keywords(&["navigate", "down"]).repeating().returns_value().remote_in_alternate(),
        command("pane.focus_next", "Focus Next Pane", "Pane", Pane).repeating().returns_value().remote_in_alternate(),
        command("pane.focus_previous", "Focus Previous Pane", "Pane", Pane).repeating().returns_value().remote_in_alternate(),
        command("client.navigate.back", "Back", "Go", Window).aliases(&["back"]).keywords(&["history", "previous", "last", "where"]).hosted_result(),
        command("client.navigate.forward", "Forward", "Go", Window).aliases(&["forward"]).keywords(&["history", "next"]).hosted_result(),
        command("pane.move", "Move Pane", "Pane", Pane).arguments(json!({"direction":{"type":"string","enum":["left","right","up","down"]}}), &["direction"]).returns_value().remote_in_alternate(),
        command("pane.move.left", "Move Pane Left", "Pane", Pane).via("pane.move").returns_value().remote_in_alternate(),
        command("pane.move.right", "Move Pane Right", "Pane", Pane).via("pane.move").returns_value().remote_in_alternate(),
        command("pane.move.up", "Move Pane Up", "Pane", Pane).via("pane.move").returns_value().remote_in_alternate(),
        command("pane.move.down", "Move Pane Down", "Pane", Pane).via("pane.move").returns_value().remote_in_alternate(),
        command("pane.float", "Float Pane", "Pane", Pane),
        command("pane.new_floating", "New Floating Terminal", "Layers", Window).aliases(&["layer.new_floating"]).keywords(&["overlay", "popup", "float"]).returns_value(),
        command("pane.minimize_floating", "Minimize Floating Pane", "Pane", Pane).returns_value().remote_in_alternate(),
        command("pane.minimize_all_floating", "Minimize All Floating Panes", "Pane", Pane).returns_value().remote_in_alternate(),
        command("pane.zoom", "Zoom / Unzoom Pane", "Pane", Pane).aliases(&["pane.zoom_toggle"]).keywords(&["maximize", "fullscreen", "focus"]).returns_value().remote_in_alternate(),
        command("pane.close", "Close Pane", "Pane", Pane).keywords(&["close", "kill", "block"]),
        command("pane.close_others", "Close Other Panes…", "Pane", Pane),
        command("pane.arrange", "Arrange Panes…", "Pane", Pane).arguments(json!({
            "mode":{"type":"string","enum":["split","swap"]}, "block_id":{"type":"string"}, "anchor_id":{"type":"string"},
            "direction":{"type":"string","enum":["left","right","up","down"]}, "percent":{"type":"integer","minimum":1,"maximum":99}, "pair":{"type":"boolean"}
        }), &[]).alternate().returns_value(),
        command("pane.balance", "Balance Panes", "Pane", Pane).returns_value().remote_in_alternate(),
        command("pane.resize", "Resize Pane", "Pane", Pane).arguments(json!({"direction":{"type":"string","enum":["left","right","up","down"]},"amount":{"type":"number","exclusiveMinimum":0}}), &["direction"]).repeating().returns_value().remote_in_alternate(),
        command("pane.move_to_new_tab", "Move Pane to New Tab", "Pane", Pane).alternate().returns_value().since(31),
        command("pane.move_to_tab", "Move Pane to Tab…", "Pane", Pane),
        command("pane.go_to_directory", "Go to Directory…", "Pane", Pane),
        command("pane.go_to", "Go to Pane…", "Pane", Window).alternate().returns_value(),
        command("pane.view_activity", "View Activity", "Activity", Window).aliases(&["app.view_activity"]).keywords(&["agents", "blocked", "working", "status"]).remote_in_alternate(),
        command("pane.insert_path", "Insert Path…", "Pane", Pane),
        command("pane.insert_photo", "Insert Photo…", "Pane", Pane),
        command("pane.insert_file", "Insert File…", "Pane", Pane),
        command("pane.copy_id", "Copy Pane ID", "Pane", Pane).returns_value(),
        command("pane.rename", "Rename Pane…", "Pane", Pane),
        command("pane.paste", "Paste", "Edit", Terminal).aliases(&["terminal.paste"]).keywords(&["clipboard"]),
        command("pane.copy", "Copy", "Edit", Terminal).aliases(&["terminal.copy"]).keywords(&["clipboard", "yank"]),
        command("pane.link.copy", "Copy Pane Link", "Edit", Pane).alternate().keywords(&["handoff", "session", "clipboard"]),
        command("pane.select_all", "Select All", "Edit", Terminal).aliases(&["terminal.select_all"]).keywords(&["selection"]),
        command("pane.copy_mode.enter", "Enter Copy Mode", "Pane", Terminal),
        command("pane.copy_mode.exit", "Leave Copy Mode", "Pane", CopyMode),
        command("pane.copy_mode.move", "Move Copy Cursor", "Pane", CopyMode).arguments(json!({"to":{"type":"string","enum":["left","right","up","down","word_forward","word_backward","word_end","big_word_forward","big_word_backward","big_word_end","line_start","line_first_non_blank","line_end","screen_top","screen_middle","screen_bottom","half_page_up","half_page_down","page_up","page_down","scroll_up","scroll_down","history_top","history_bottom","paragraph_backward","paragraph_forward","matching_bracket"]},"count":{"type":"integer"},"select":{"type":"boolean"}}), &["to"]).repeating(),
        command("pane.copy_mode.select", "Select in Copy Mode", "Pane", CopyMode).arguments(json!({"mode":{"type":"string","enum":["char","line","block"]}}), &["mode"]),
        command("pane.copy_mode.swap_ends", "Swap Selection Ends", "Pane", CopyMode),
        command("pane.copy_mode.yank", "Copy Selection", "Pane", CopyMode),
        command("pane.copy_mode.copy_to_line_end", "Copy to End of Line", "Pane", CopyMode),
        command("pane.copy_mode.search", "Search in Copy Mode…", "Pane", CopyMode).arguments(json!({"direction":{"type":"string","enum":["forward","backward"]}}), &["direction"]),
        command("pane.copy_mode.search_again", "Repeat Search", "Pane", CopyMode).arguments(json!({"direction":{"type":"string","enum":["same","opposite"]}}), &["direction"]).repeating(),
        command("pane.copy_mode.find", "Find Character", "Pane", CopyMode).arguments(json!({"direction":{"type":"string","enum":["forward","backward"]},"till":{"type":"boolean"}}), &["direction"]),
        command("pane.copy_mode.find_again", "Repeat Character Search", "Pane", CopyMode).arguments(json!({"direction":{"type":"string","enum":["same","opposite"]}}), &["direction"]).repeating(),
        command("pane.copy_mode.count", "Enter Repeat Count", "Pane", CopyMode).arguments(json!({"digit":{"type":"integer"}}), &["digit"]),
        command("pane.send_key", "Send Key", "Pane", Terminal).arguments(json!({"key":{"type":"string"}}), &["key"]).repeating(),
        command("client.key.forward", "Forward Key to Rex", "Pane", Key).hidden().repeating(),
        command("client.prompt.previous", "Jump to Previous Prompt", "Terminal", Terminal).aliases(&["terminal.prompt_prev"]).keywords(&["osc133", "command"]).repeating(),
        command("client.prompt.next", "Jump to Next Prompt", "Terminal", Terminal).aliases(&["terminal.prompt_next"]).keywords(&["osc133", "command"]).repeating(),
        command("client.scroll.page_up", "Scroll Page Up", "Terminal", Terminal).aliases(&["terminal.scroll_page_up"]).keywords(&["scrollback"]).repeating(),
        command("client.scroll.page_down", "Scroll Page Down", "Terminal", Terminal).aliases(&["terminal.scroll_page_down"]).keywords(&["scrollback"]).repeating(),
        command("client.scroll.lines", "Scroll by Lines", "Pane", Terminal).arguments(json!({"count":{"type":"integer"}}), &["count"]).repeating(),
        command("client.scroll.pages", "Scroll by Pages", "Pane", Terminal).arguments(json!({"count":{"type":"number"}}), &["count"]).repeating(),
        command("client.scroll.top", "Scroll to Top", "Terminal", Terminal).aliases(&["terminal.scroll_top"]).keywords(&["scrollback", "home"]),
        command("client.scroll.bottom", "Scroll to Bottom", "Terminal", Terminal).aliases(&["terminal.scroll_bottom"]).keywords(&["scrollback", "end"]),
        command("client.quick_look", "Quick Look Path…", "Files", Pane).aliases(&["files.quick_look"]).keywords(&["preview", "inspect"]),
        // Keys
        command("client.mode.enter", "Enter Key Mode", "Keymap", Application).keywords(&["mode", "vim", "resize"]).arguments(json!({"name":{"type":"string"},"once":{"type":"boolean"}}), &["name"]).remote(),
        command("client.mode.exit", "Exit Key Mode", "Keymap", Application).keywords(&["mode", "leave"]).remote(),
        command("client.mode.exit_all", "Exit All Key Modes", "Keymap", Application).keywords(&["mode", "reset"]).remote(),
        command("client.list.next", "Next List Item", "Keys", Picker).hidden().repeating().remote(),
        command("client.list.previous", "Previous List Item", "Keys", Picker).hidden().repeating().remote(),
        command("client.key_hints.show", "Show Key Hints", "Keys", Prefix).hidden().remote(),
        // Find
        command("client.find.open", "Find in Terminal…", "Edit", Terminal).aliases(&["terminal.find"]).keywords(&["search", "grep"]),
        command("client.find.next", "Find Next", "Edit", Terminal).aliases(&["terminal.find_next"]).keywords(&["search"]).repeating(),
        command("client.find.previous", "Find Previous", "Edit", Terminal).aliases(&["terminal.find_previous"]).keywords(&["search"]).repeating(),
        // View
        command("client.font.increase", "Increase Font Size", "View", Window).aliases(&["terminal.font_increase"]).keywords(&["zoom", "bigger"]).repeating().remote_in_alternate(),
        command("client.font.decrease", "Decrease Font Size", "View", Window).aliases(&["terminal.font_decrease"]).keywords(&["zoom", "smaller"]).repeating().remote_in_alternate(),
        command("client.font.reset", "Reset Font Size", "View", Window).aliases(&["terminal.font_reset"]).keywords(&["zoom", "actual"]).remote_in_alternate(),
        command("client.sidebar.toggle", "Toggle Sidebar", "View", Window).aliases(&["app.toggle_sidebar"]).keywords(&["hosts", "sessions", "drawer"]).remote().returns_value(),
        command("client.sidebar.activity.toggle", "Toggle Activity View", "View", Window).alternate().remote(),
        command("client.sidebar.activity.by_session", "Group Activity by Session", "View", Window).alternate().remote(),
        command("client.sidebar.activity.by_priority", "Group Activity by Priority", "View", Window).alternate().remote(),
        command("client.sidebar.filter.focus", "Filter Sidebar", "View", Window).alternate().remote(),
        command("client.tab_style.toggle", "Switch Tab Position", "View", Window).alternate().remote().returns_value(),
        command("client.toolbar.reveal", "Show Toolbar", "View", Window).alternate(),
        command("client.pane_header.reveal", "Show Pane Header", "View", Terminal).alternate(),
        command("client.theme.change", "Choose Theme…", "View", Window).arguments(json!({"name":{"type":"string"}}), &[]).alternate().returns_value(),
        command("client.theme.import", "Import Theme…", "View", Window).arguments(json!({"path":{"type":"string"}}), &["path"]).alternate(),
        command("client.appearance.switch_mode", "Switch Appearance", "View", Window).arguments(json!({"mode":{"type":"string","enum":["light","dark","toggle"]}}), &["mode"]).alternate().remote().returns_value(),
        command("client.config.copy_path", "Copy Rex Configuration Path", "View", Application).remote(),
        command("client.config.reload", "Reload Server Configuration", "General", Application).aliases(&["app.reload_config"]).keywords(&["lua", "config", "reload"]).remote().returns_value(),
        // Olo
        command("app.hosts", "Hosts and Ports…", "Network", Host).keywords(&["ssh", "remote", "tailscale", "tunnels", "ports"]).interactive(),
        command("host.account", "Set Up This Host’s Account…", "Network", Host).keywords(&["account", "claude", "codex", "antigravity", "agy", "install", "agents", "git"]).interactive(),
        command("host.manage", "Manage Host…", "Network", Host).keywords(&["host", "helper", "bridge", "skill", "install", "remove", "server"]).interactive(),
        command("host.move", "Move to Another Host…", "Network", Host).keywords(&["move", "migrate", "host", "account", "home", "copy", "server"]).interactive(),
        command("host.permissions", "This Host’s Permissions…", "Network", Host).keywords(&["permissions", "grants", "links", "passwords", "clipboard", "ssh", "screens"]),
        command("app.quit", "Quit Olo Rex Client", "General", Application).keywords(&["exit", "quit"]).interactive(),
        command("pane.broadcast_toggle", "Toggle Broadcast Input to Window", "Pane", Pane).keywords(&["sync", "all panes"]).interactive(),
        command("terminal.clear_scrollback", "Clear Scrollback", "Terminal", Terminal).keywords(&["cls", "clear"]),
        command("terminal.reset", "Reset Terminal", "Terminal", Terminal).keywords(&["ris", "hard reset"]),
        command("terminal.copy_mode", "Enter / Exit Copy Mode", "Terminal", Terminal).keywords(&["vim", "tmux", "scroll", "select"]),
        command("terminal.select_output", "Select Last Command Output", "Terminal", Terminal).keywords(&["osc133", "copy"]),
        command("terminal.export_text", "Export Screen as Plain Text…", "Terminal", Terminal).keywords(&["save", "dump"]).interactive(),
        command("terminal.export_html", "Export Screen as HTML…", "Terminal", Terminal).keywords(&["save", "html"]).interactive(),
        command("files.open_in_tracker", "Open in Tracker", "Files", Pane).keywords(&["finder", "folder", "tracker", "browse", "files"]).interactive(),
        command("agent.keep_going_toggle", "Toggle Keep It Going", "Agents", Window).keywords(&["nudge", "continue", "autonomous"]).interactive(),
        command("agent.auto_approve_toggle", "Toggle Auto Approve", "Agents", Window).keywords(&["approve", "yes", "permission", "agent", "proceed"]).interactive(),
        command("agent.jump_next_blocked", "Jump to Next Blocked Agent", "Agents", Window).keywords(&["attention", "prompt", "waiting"]).interactive(),
        command("agent.mark_all_read", "Mark All Read", "Agents", Window).keywords(&["clear", "unread", "badge"]).interactive(),
        command("olo.passwords.fill", "Fill Password from Olo Passwords", "Olo Bridge", Pane).keywords(&["keychain", "op", "secret"]).interactive(),
        command("olo.install_remote_skill", "Install Olo’s Skill for Agents", "Olo Bridge", Pane).keywords(&["skill", "claude", "codex", "agent"]).interactive(),
    ]
}
