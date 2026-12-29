//! OTalk Rex keeps its own presentation choices. The first launch takes
//! values from Olo Rex Client without importing host grants or changing
//! the desktop's Preferences.

pub(crate) mod agents;
mod catalog;
mod contract;
mod library;
mod profile;
#[cfg(test)]
mod tests;
mod themes;

use super::{BarBehavior, SchemeChoice, Settings, TEXT_SIZE, TEXT_SIZES, ToolbarLayout};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub use catalog::SETTINGS;
pub(crate) use contract::SOUNDS;
pub use contract::{Channels, Kind, spec};
pub use library::ThemeEdit;
pub(crate) use library::ThemeImport;
pub use profile::{current, initialize, update};
pub(crate) use profile::{follow_title_size, initialized};
pub use themes::resolve_theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    All,
    Activity,
    Appearance,
    Layout,
    Workspace,
    Metrics,
    Palette,
    Cursor,
    Input,
    Desktop,
    Links,
    Connection,
}

#[derive(Clone, Copy, Debug)]
pub struct Setting {
    pub id: &'static str,
    pub title: &'static str,
    pub group: &'static str,
    pub effect: Effect,
    pub kind: Kind,
}

pub(crate) const UNDO_LIMIT: &str = "client.setting.interface.undo_close.seconds";
pub(crate) const DEFAULT_UNDO_SECONDS: u32 = 60;

const PREFIX: &str = "client.setting.";
const SIDEBAR: &str = "client.setting.interface.window.sidebar_text_size";

fn setting(id: &str) -> Result<&'static Setting, String> {
    SETTINGS.iter().find(|s| s.id == id).ok_or_else(|| "Unknown Olo Rex Client setting.".to_owned())
}

/// A declaration alone does not enable a command. Every setting here
/// has a consumer in the alternate client.
pub fn supported(id: &str) -> bool {
    matches!(
        id.strip_prefix(PREFIX),
        Some(
            "notifications.overview.position"
                | "notifications.activity.idle_in_activity"
                | "notifications.activity.system_notifications"
                | "notifications.activity.dock_badge"
                | "notifications.activity.tab_activity"
                | "notifications.activity.sounds"
                | "notifications.activity.sound_volume"
                | "notifications.activity.status_working"
                | "notifications.activity.status_blocked"
                | "notifications.macos.terminal_notifications"
                | "notifications.activity.status_error"
                | "notifications.activity.status_done"
                | "interface.appearance.scheme"
                | "interface.appearance.style"
                | "interface.appearance.tint"
                | "interface.animation.style"
                | "interface.active_panes.active_border_animation"
                | "interface.toolbar.layout"
                | "interface.toolbar.auto_hide_toolbar"
                | "interface.app_icon.selection"
                | "interface.app_icon.show_app_icon"
                | "interface.launch.show_window"
                | "interface.panes.headers"
                | "interface.panes.density"
                | "interface.tab_behavior.fill"
                | "interface.tabs.color"
                | "interface.tabs.shell_icon_theme"
                | "interface.tabs.count"
                | "interface.active_panes.active_border"
                | "interface.active_panes.active_border_color"
                | "interface.active_panes.active_border_opacity"
                | "interface.window.sidebar_text_size"
                | "interface.window.window_width"
                | "interface.window.sidebar_swipe"
                | "interface.keyboard_trackpad.use_gestures"
                | "interface.inactive_panes.content_opacity"
                | "interface.inactive_panes.surface_opacity"
                | "interface.undo_close.confirm"
                | "interface.undo_close.seconds"
                | "interface.tab_closing.last_tab"
                | "interface.pane_padding.horizontal"
                | "interface.pane_padding.vertical"
                | "interface.pane_padding.color"
                | "interface.pane_padding.program_background"
                | "developer.experimental.new_quick_switcher"
                | "developer.mode.enabled"
                | "developer.experimental.terminal_anchor"
                | "interface.splits_focus.autobalance"
                | "interface.splits_focus.focus_follows_mouse"
                | "themes.light.palette"
                | "themes.dark.palette"
                | "themes.light.extended_palette"
                | "themes.dark.extended_palette"
                | "terminal.typography.size"
                | "terminal.typography.font"
                | "terminal.typography.line_height"
                | "terminal.advanced_fonts.character_spacing"
                | "terminal.colors.contrast"
                | "terminal.colors.bold_bright"
                | "terminal.colors.display_p3"
                | "terminal.cursor.shaders"
                | "terminal.cursor.shader"
                | "terminal.resizing.smooth"
                | "terminal.cursor.style"
                | "terminal.cursor.force"
                | "terminal.cursor.blink"
                | "terminal.cursor.interval"
                | "terminal.advanced_fonts.bold_italic"
                | "terminal.advanced_fonts.fallback_fonts"
                | "terminal.advanced_fonts.ligatures"
                | "terminal.advanced_fonts.smoothing"
                | "terminal.advanced_fonts.synthesize"
                | "terminal.typography.style"
                | "terminal.colors.palette"
                | "terminal.scrolling.smooth"
                | "terminal.selection.foreground"
                | "terminal.selection.background"
                | "terminal.selection.copy_on_select"
                | "terminal.selection.play_animation_on_copy"
                | "terminal.selection.corners"
                | "terminal.keyboard.sequence_hints"
                | "terminal.keyboard.option"
                | "terminal.new_sessions.default_folder"
                | "terminal.shell.command"
                | "terminal.links.custom_schemes"
                | "terminal.path_browser.recent_paths"
                | "terminal.titles.prefer_generated"
                | "remote_hosts.ssh.agent"
                | "remote_hosts.ssh.custom_path"
        )
    )
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Never,
    #[default]
    Automatic,
    Always,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum LastTab {
    CloseSession,
    #[default]
    KeepSession,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OptionKey {
    #[default]
    Automatic,
    ComposesCharacters,
    SendsAlt,
    LeftSendsAlt,
    RightSendsAlt,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CustomSchemes {
    #[default]
    Ask,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Launcher {
    pub show_window: bool,
    pub icon: &'static str,
    pub presence: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSettings {
    pub confirm: Confirm,
    pub undo_seconds: u32,
    pub last_tab: LastTab,
    pub autobalance: bool,
    pub focus_follows_mouse: bool,
    pub shell: Option<String>,
    pub default_folder: Option<String>,
}

impl Default for WorkspaceSettings {
    fn default() -> Self {
        Self { confirm: Confirm::default(), undo_seconds: DEFAULT_UNDO_SECONDS, last_tab: LastTab::default(), autobalance: false, focus_follows_mouse: false, shell: None, default_folder: None }
    }
}

/// Resolved once per edit so measuring a cell never reads the preferences file.
#[derive(Clone, Debug, PartialEq)]
pub struct Typography {
    pub family: Option<String>,
    pub line_height: f32,
    pub spacing: f32,
    pub padding: (f32, f32),
    pub contrast: f32,
    pub bold_bright: bool,
    pub pane: olo_rex_term::settings::PaneStyle,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choices {
    values: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agent_sockets: BTreeMap<String, String>,
    #[serde(default)]
    palettes: BTreeMap<String, olo_rex_vt::TerminalTheme>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    custom_themes: BTreeMap<String, library::SavedTheme>,
    #[serde(default)]
    last_right: bool,
}

#[derive(Clone, Debug)]
pub struct SettingsModel {
    choices: Choices,
    // A missing key follows Window title size. A saved number, even 12,
    // is an explicit choice. Revert must remember which one the user had.
    desktop_sidebar: Value,
    // The built-in editor and the native panel can stay open together.
    opened: Arc<Choices>,
    hosted: Arc<Choices>,
}

impl SettingsModel {
    pub fn from_native(native: &Settings) -> Self {
        let mut choices = Choices {
            values: SETTINGS.iter().filter(|s| s.id != SIDEBAR).map(|s| (s.id.into(), s.default_value())).collect(),
            agent_sockets: BTreeMap::new(),
            palettes: BTreeMap::new(),
            custom_themes: BTreeMap::new(),
            last_right: false,
        };
        let v = &mut choices.values;
        let scheme = match native.scheme_choice {
            SchemeChoice::Auto => "auto",
            SchemeChoice::Light => "light",
            SchemeChoice::Dark => "dark",
        };
        let layout = match native.toolbar_layout {
            ToolbarLayout::Above => "above",
            ToolbarLayout::Side if native.legacy_right_tabs => "right",
            ToolbarLayout::Side => "left",
        };
        choices.last_right = layout == "right";
        let headers = match native.pane_header_behavior {
            BarBehavior::Always => "always_show",
            BarBehavior::Hidden if native.legacy_hover => "on_hover",
            BarBehavior::Hidden => "hidden",
        };
        let size = if native.font_size.is_finite() && native.font_size > 0. { native.font_size.clamp(TEXT_SIZES.0, TEXT_SIZES.1) } else { TEXT_SIZE };
        for (suffix, value) in [
            ("interface.appearance.scheme", json!(scheme)),
            ("interface.toolbar.layout", json!(layout)),
            ("interface.panes.headers", json!(headers)),
            ("notifications.activity.idle_in_activity", json!(native.activity_include_idle)),
            ("terminal.typography.size", json!(size)),
            ("themes.light.palette", json!(native.light_theme_id.as_deref().unwrap_or(""))),
            ("themes.dark.palette", json!(native.dark_theme_id.as_deref().unwrap_or(""))),
        ] {
            v.insert(format!("{PREFIX}{suffix}"), value);
        }
        for (state, enabled) in [("blocked", native.notices.blocked), ("error", native.notices.failed), ("done", native.notices.done)] {
            v.get_mut(&format!("{PREFIX}notifications.activity.status_{state}")).unwrap()["notifications"] = json!(enabled);
        }
        let opened = Arc::new(choices.clone());
        Self { hosted: opened.clone(), opened, choices, desktop_sidebar: json!(olo_kit::style::PLAIN_SIZE) }
    }

    fn resolved(&self, id: &str) -> Option<&Value> {
        self.choices.values.get(id).or_else(|| (id == SIDEBAR).then_some(&self.desktop_sidebar))
    }

    pub fn read(&self, id: &str) -> Option<Value> {
        self.resolved(id).cloned()
    }

    pub(crate) fn value(&self, id: &str) -> &Value {
        self.resolved(id).expect("validated setting")
    }

    pub(crate) fn text(&self, id: &str) -> &str {
        self.value(id).as_str().expect("validated text setting")
    }

    fn optional(&self, id: &str) -> Option<String> {
        let value = self.text(id);
        (!value.is_empty()).then(|| value.to_owned())
    }

    pub(crate) fn flag(&self, id: &str) -> bool {
        self.value(id).as_bool().expect("validated switch setting")
    }

    pub(crate) fn number(&self, id: &str) -> f32 {
        self.value(id).as_f64().expect("validated numeric setting") as f32
    }

    pub fn launcher(&self) -> Launcher {
        let selected = |id: &str| {
            let Kind::Choice(default, options) = setting(id).expect("launcher setting").kind else { unreachable!() };
            options.iter().copied().find(|option| *option == self.text(id)).unwrap_or(default)
        };
        Launcher {
            show_window: self.flag("client.setting.interface.launch.show_window"),
            icon: selected("client.setting.interface.app_icon.selection"),
            presence: selected("client.setting.interface.app_icon.show_app_icon"),
        }
    }

    pub fn workspace(&self) -> WorkspaceSettings {
        WorkspaceSettings {
            undo_seconds: self.number(UNDO_LIMIT) as u32,
            confirm: match self.text("client.setting.interface.undo_close.confirm") {
                "never" => Confirm::Never,
                "always" => Confirm::Always,
                _ => Confirm::Automatic,
            },
            last_tab: if self.text("client.setting.interface.tab_closing.last_tab") == "close_session" { LastTab::CloseSession } else { LastTab::KeepSession },
            autobalance: self.flag("client.setting.interface.splits_focus.autobalance"),
            focus_follows_mouse: self.flag("client.setting.interface.splits_focus.focus_follows_mouse"),
            shell: self.optional("client.setting.terminal.shell.command"),
            default_folder: self.optional("client.setting.terminal.new_sessions.default_folder"),
        }
    }

    pub fn custom_schemes(&self) -> CustomSchemes {
        match self.text("client.setting.terminal.links.custom_schemes") {
            "never" => CustomSchemes::Never,
            "always" => CustomSchemes::Always,
            _ => CustomSchemes::Ask,
        }
    }

    pub fn option_key(&self) -> OptionKey {
        match self.text("client.setting.terminal.keyboard.option") {
            "composes_characters" => OptionKey::ComposesCharacters,
            "sends_alt" => OptionKey::SendsAlt,
            "left_sends_alt" => OptionKey::LeftSendsAlt,
            "right_sends_alt" => OptionKey::RightSendsAlt,
            _ => OptionKey::Automatic,
        }
    }

    pub fn animation_style(&self) -> Option<olo_rex_term::settings::MotionStyle> {
        use olo_rex_term::settings::MotionStyle;
        match self.text("client.setting.interface.animation.style") {
            "snappy" => Some(MotionStyle::Snappy),
            "natural" => Some(MotionStyle::Natural),
            _ => None,
        }
    }

    pub fn animation_time(&self) -> Option<std::time::Duration> {
        self.animation_style().map(|style| style.duration())
    }

    pub fn new_quick_switcher(&self) -> bool {
        self.flag("client.setting.developer.experimental.new_quick_switcher")
    }

    pub fn sequence_hints(&self) -> bool {
        self.flag("client.setting.terminal.keyboard.sequence_hints")
    }

    /// Check quoted arguments without changing the command sent to sh.
    /// Let the shell parse substitutions, comments and compound commands.
    fn check_shell_quotes(command: &str) -> Result<(), String> {
        let mut quote = None;
        let mut chars = command.chars();
        while let Some(c) = chars.next() {
            match (quote, c) {
                (Some(open), end) if open == end => quote = None,
                (Some('\''), _) => {}
                (_, '\\') => {
                    chars.next();
                }
                (_, '$' | '`') | (None, '#' | '(' | ')' | '<' | '>' | '|' | '&' | ';') => return Ok(()),
                (None, '\'' | '"') => quote = Some(c),
                _ => {}
            }
        }
        if quote.is_some() {
            return Err("Check the quotes and backslashes in the shell command.".into());
        }
        Ok(())
    }

    pub fn developer_mode(&self) -> bool {
        self.flag("client.setting.developer.mode.enabled")
    }

    pub fn at_default(&self, setting: &Setting) -> bool {
        let id = setting.id;
        if id == SIDEBAR {
            return !self.choices.values.contains_key(id);
        }
        self.value(id) == &setting.default_value() && !self.choices.palettes.contains_key(id) && (id != "client.setting.interface.toolbar.layout" || !self.choices.last_right)
    }

    pub fn changed(&self, id: &str) -> bool {
        self.changed_from(id, &self.opened)
    }

    pub(crate) fn changed_in_host(&self, id: &str) -> bool {
        self.changed_from(id, &self.hosted)
    }

    fn changed_from(&self, id: &str, before: &Choices) -> bool {
        self.choices.values.get(id) != before.values.get(id)
            || self.choices.palettes.get(id) != before.palettes.get(id)
            || (id == "client.setting.interface.toolbar.layout" && self.choices.last_right != before.last_right)
    }

    pub fn recent_paths(&self) -> bool {
        self.flag("client.setting.terminal.path_browser.recent_paths")
    }

    pub fn cursor_style(&self) -> olo_rex_vt::CursorStyle {
        match self.text("client.setting.terminal.cursor.style") {
            "bar" => olo_rex_vt::CursorStyle::Bar,
            "underline" => olo_rex_vt::CursorStyle::Underline,
            _ => olo_rex_vt::CursorStyle::Block,
        }
    }

    pub fn right_tabs(&self) -> bool {
        self.text("client.setting.interface.toolbar.layout") == "right"
    }

    pub fn toggle_tabs(&mut self) -> Result<Effect, String> {
        let layout = if self.text("client.setting.interface.toolbar.layout") != "above" {
            "above"
        } else if self.choices.last_right {
            "right"
        } else {
            "left"
        };
        self.apply("client.setting.interface.toolbar.layout", &json!({"value":layout}))
    }

    pub fn apply(&mut self, id: &str, args: &Value) -> Result<Effect, String> {
        let mut setting = *setting(id)?;
        if id == SIDEBAR
            && let Kind::Number(default, ..) = &mut setting.kind
        {
            *default = self.desktop_sidebar.as_f64().expect("desktop title size");
        }
        let value = if id == agents::AGENT && args.as_object().is_some_and(|args| args.is_empty()) { json!(self.next_agent(&setting)) } else { setting.proposed(self.value(id), args)? };
        if !supported(id) {
            return Err(format!("{} is unavailable on this desktop.", setting.title));
        }
        match id {
            "client.setting.terminal.shell.command" => Self::check_shell_quotes(value.as_str().unwrap())?,
            agents::AGENT => self.choose_agent(value.as_str().unwrap())?,
            agents::SOCKET => Self::validate_agent(self.text(agents::AGENT), value.as_str().unwrap(), &self.choices.agent_sockets)?,
            "client.setting.interface.toolbar.layout" if value != "above" => self.choices.last_right = value == "right",
            "client.setting.themes.light.palette" | "client.setting.themes.dark.palette" => return self.set_palette(id, value.as_str().unwrap()),
            _ => {}
        }
        if id == SIDEBAR && args.get("value").is_none() && value == self.desktop_sidebar && (args["reset"] == true || !self.choices.values.contains_key(id)) {
            self.choices.values.remove(id);
        } else {
            self.choices.values.insert(id.to_owned(), value);
        }
        Ok(setting.effect)
    }

    /// Revert is relative to when this settings window opened.
    pub fn begin_edit(&mut self) {
        self.opened = Arc::new(self.choices.clone());
    }

    pub(crate) fn begin_host_edit(&mut self) {
        self.hosted = Arc::new(self.choices.clone());
    }

    pub fn defaults(&mut self, scope: &str) -> Result<Vec<Effect>, String> {
        self.restore(scope, None)
    }

    pub fn revert(&mut self, scope: &str) -> Result<Vec<Effect>, String> {
        self.restore(scope, Some(self.opened.clone()))
    }

    pub(crate) fn revert_host(&mut self, scope: &str) -> Result<Vec<Effect>, String> {
        self.restore(scope, Some(self.hosted.clone()))
    }

    fn restore(&mut self, scope: &str, before: Option<Arc<Choices>>) -> Result<Vec<Effect>, String> {
        let scope = scope.strip_prefix(PREFIX).unwrap_or(scope);
        let selected = |s: &Setting| {
            let key = &s.id[PREFIX.len()..];
            (scope == "all" || scope == key || key.strip_prefix(scope).is_some_and(|s| s.starts_with('.')) || scope.eq_ignore_ascii_case(s.group)) && supported(s.id)
        };
        // A single-row reset must leave the selected agent with its socket.
        // Only a group reset includes the other providers’ paths.
        let agent_after = |id: &str| {
            let spec = setting(id).expect("SSH preference");
            if !selected(spec) { self.value(id).clone() } else { before.as_ref().map_or_else(|| spec.default_value(), |old| old.values[id].clone()) }
        };
        let restore_paths = selected(setting(agents::AGENT)?) && selected(setting(agents::SOCKET)?);
        let paths = restore_paths.then(|| before.as_ref().map(|old| old.agent_sockets.clone()).unwrap_or_default());
        Self::validate_agent(agent_after(agents::AGENT).as_str().unwrap(), agent_after(agents::SOCKET).as_str().unwrap(), paths.as_ref().unwrap_or(&self.choices.agent_sockets))?;
        let mut found = false;
        let mut effects = Vec::new();
        if let Some(paths) = paths
            && paths != self.choices.agent_sockets
        {
            self.choices.agent_sockets = paths;
            effects.push(Effect::Connection);
        }
        for setting in SETTINGS.iter().filter(|s| selected(s)) {
            let id = setting.id;
            found = true;
            let next = before.as_ref().map_or_else(|| (id != SIDEBAR).then(|| setting.default_value()), |old| old.values.get(id).cloned());
            let mut changed = self.choices.values.get(id) != next.as_ref();
            if id == "client.setting.interface.toolbar.layout" {
                let right = before.as_ref().is_some_and(|old| old.last_right);
                changed |= right != self.choices.last_right;
                self.choices.last_right = right;
            }
            let palette = before.as_ref().and_then(|old| old.palettes.get(id));
            if self.choices.palettes.get(id) != palette {
                changed = true;
                if let Some(theme) = palette {
                    self.choices.palettes.insert(id.into(), theme.clone());
                } else {
                    self.choices.palettes.remove(id);
                }
            }
            if changed {
                if let Some(next) = next {
                    self.choices.values.insert(id.to_owned(), next);
                } else {
                    self.choices.values.remove(id);
                }
                if !effects.contains(&setting.effect) {
                    effects.push(setting.effect);
                }
            }
        }
        if !found {
            return Err("No editable preferences in that section.".into());
        }
        Ok(effects)
    }

    /// Copy only the client choices. Saved hosts, grants, shortcuts and
    /// the native client's migration history never pass through this model.
    pub fn apply_to(&self, native: &mut Settings) {
        self.apply_in(native, olo_theme::ThemeMode::Light);
    }

    pub(crate) fn apply_in(&self, native: &mut Settings, mode: olo_theme::ThemeMode) {
        native.scheme_choice = match self.text("client.setting.interface.appearance.scheme") {
            "dark" => SchemeChoice::Dark,
            "light" => SchemeChoice::Light,
            _ => SchemeChoice::Auto,
        };
        native.toolbar_layout = if self.text("client.setting.interface.toolbar.layout") == "above" { ToolbarLayout::Above } else { ToolbarLayout::Side };
        native.pane_header_behavior = if self.text("client.setting.interface.panes.headers") == "always_show" { BarBehavior::Always } else { BarBehavior::Hidden };
        native.font_size = self.number("client.setting.terminal.typography.size");
        native.activity_include_idle = self.flag("client.setting.notifications.activity.idle_in_activity");
        native.light_theme_id = self.optional("client.setting.themes.light.palette");
        native.dark_theme_id = self.optional("client.setting.themes.dark.palette");
        let notices = self.flag("client.setting.notifications.activity.system_notifications");
        native.notices.blocked = notices && self.value("client.setting.notifications.activity.status_blocked")["notifications"] == true;
        native.notices.failed = notices && self.value("client.setting.notifications.activity.status_error")["notifications"] == true;
        native.notices.done = notices && self.value("client.setting.notifications.activity.status_done")["notifications"] == true;
        native.typography = Some(self.typography(self.effective_dark(mode)));
    }

    fn typography(&self, dark: bool) -> Typography {
        let bold_bright = match self.text("client.setting.terminal.colors.bold_bright") {
            "always" => true,
            "light_themes" => !dark,
            "dark_themes" => dark,
            _ => false,
        };
        let (spacing, spacing_unit) = contract::character_spacing(self.text("client.setting.terminal.advanced_fonts.character_spacing")).unwrap_or_default();
        Typography {
            family: self.optional("client.setting.terminal.typography.font"),
            line_height: self.number("client.setting.terminal.typography.line_height"),
            spacing,
            padding: (self.number("client.setting.interface.pane_padding.horizontal"), self.number("client.setting.interface.pane_padding.vertical")),
            contrast: if self.flag("client.setting.terminal.colors.contrast") || self.flag("client.setting.terminal.colors.palette") { olo_rex_term::settings::MINIMUM_CONTRAST } else { 1. },
            bold_bright,
            pane: self.pane_style(spacing_unit),
        }
    }

    fn cursor_effect(&self) -> Option<(olo_rex_term::settings::CursorEffect, std::time::Duration)> {
        use olo_rex_term::settings::CursorEffect;
        if !self.flag("client.setting.terminal.cursor.shaders") {
            return None;
        }
        let duration = self.animation_time()?;
        let effect = match self.text("client.setting.terminal.cursor.shader") {
            "warp" => CursorEffect::Warp,
            "sweep" => CursorEffect::Sweep,
            "comet" => CursorEffect::Comet,
            "blaze" => CursorEffect::Blaze,
            "blaze_tapered" => CursorEffect::BlazeTapered,
            "blaze_no_trail" => CursorEffect::BlazeNoTrail,
            "rainbow" => CursorEffect::Rainbow,
            "gradient" => CursorEffect::Gradient,
            "frozen" => CursorEffect::Frozen,
            _ => return None,
        };
        Some((effect, duration))
    }

    fn pane_style(&self, spacing_unit: olo_rex_term::settings::SpacingUnit) -> olo_rex_term::settings::PaneStyle {
        use olo_rex_term::settings::{PaddingFill, PaneStyle, SelectionColor};
        let smooth_resize = self.flag("client.setting.terminal.resizing.smooth");
        let emphasis = self.text("client.setting.terminal.advanced_fonts.bold_italic");
        let selection = |id| match self.text(id) {
            "cell_foreground" => SelectionColor::CellForeground,
            "cell_background" => SelectionColor::CellBackground,
            _ => SelectionColor::Theme,
        };
        let blink_ms = match self.text("client.setting.terminal.cursor.blink") {
            "slow" => Some(800),
            "normal" => Some(500),
            "fast" => Some(300),
            "custom" => Some(self.number("client.setting.terminal.cursor.interval") as u32),
            _ => None,
        };
        let fallbacks = self.text("client.setting.terminal.advanced_fonts.fallback_fonts").split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect::<Vec<_>>();
        PaneStyle {
            spacing_unit,
            mono_fallback: true,
            face: self.optional("client.setting.terminal.typography.style").filter(|s| !s.eq_ignore_ascii_case("regular")),
            bold: matches!(emphasis, "both" | "bold_only"),
            italic: matches!(emphasis, "both" | "italic_only"),
            synthesize: self.flag("client.setting.terminal.advanced_fonts.synthesize"),
            smoothing: self.flag("client.setting.terminal.advanced_fonts.smoothing"),
            fallbacks: fallbacks.into(),
            ligatures: self.flag("client.setting.terminal.advanced_fonts.ligatures"),
            cursor: self.flag("client.setting.terminal.cursor.force").then(|| self.cursor_style()),
            blink_ms,
            cursor_effect: self.cursor_effect(),
            display_p3: self.flag("client.setting.terminal.colors.display_p3"),
            force_palette: self.flag("client.setting.terminal.colors.palette"),
            smooth_resize,
            resize_motion: if smooth_resize { self.animation_time() } else { None },
            selection_fg: selection("client.setting.terminal.selection.foreground"),
            selection_bg: selection("client.setting.terminal.selection.background"),
            padding_fill: match self.text("client.setting.interface.pane_padding.color") {
                "off" => PaddingFill::Off,
                "always" => PaddingFill::Always,
                _ => PaddingFill::Automatic,
            },
            program_background: self.flag("client.setting.interface.pane_padding.program_background"),
            terminal_anchor_bottom: self.text("client.setting.developer.experimental.terminal_anchor") == "bottom",
            inactive_background: self.number("client.setting.interface.inactive_panes.surface_opacity"),
            inactive_content: self.number("client.setting.interface.inactive_panes.content_opacity"),
            smooth_scroll: self.flag("client.setting.terminal.scrolling.smooth"),
            copy_on_select: self.flag("client.setting.terminal.selection.copy_on_select"),
            selection_corners: self.flag("client.setting.terminal.selection.corners"),
        }
    }
}
