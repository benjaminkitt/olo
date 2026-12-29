//! The built-in editor, the settings writer and a live offline pane share
//! this private profile. No server, agent socket or Deskbar item is started.
use super::*;
use crate::hub::{self, BlockKey, BlockRuntime, RexHub};
use crate::settings::{BarBehavior, SchemeChoice, Settings, ToolbarLayout};
use crate::ui::preferences::{appearance, gestures::Swipe};
use olo_rex_term::{
    settings::{CursorEffect, PaddingFill, SelectionColor},
    terminal_pane::Metrics,
    themes,
};
use olo_rex_vt::CursorStyle;
use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};

struct Client<'a> {
    hub: &'a RexHub,
    profile: &'a Path,
}

impl Client<'_> {
    fn edit(&self, edit: Edit) -> Vec<Row> {
        let answer = self.hub.rt.block_on(submit(edit.clone())).unwrap_or_else(|error| panic!("{edit:?}: {error}"));
        assert_eq!(snapshot().unwrap(), answer, "{edit:?}");
        let saved = SettingsModel::load(self.profile, &Settings::default()).unwrap_or_else(|error| panic!("{edit:?}: {error}"));
        for (now, disk) in answer.iter().zip(rows(&saved).unwrap()) {
            assert_eq!(now.id, disk.id);
            assert_eq!(now.value, disk.value, "{} after {edit:?}", now.id);
            assert_eq!(now.at_default, disk.at_default, "{} after {edit:?}", now.id);
        }
        answer
    }

    fn defaults(&self, suffix: &str) {
        self.edit(Edit::Defaults(Scope::Setting(id(suffix))));
    }

    fn grid(&self) -> Metrics {
        let settings = self.hub.state.lock().unwrap().settings.clone();
        Metrics::from_settings(1.5, &settings)
    }
}

fn id(suffix: &str) -> String {
    format!("client.setting.{suffix}")
}

fn check(actual: &[Row], expected: &[Row], step: &str) {
    assert_eq!(actual.len(), expected.len());
    assert_eq!(actual.iter().filter(|row| row.id != otalk::UNDO_LIMIT).count(), 88);
    assert_eq!(actual.iter().filter(|row| row.id == otalk::UNDO_LIMIT).count(), 1);
    for (row, wanted) in actual.iter().zip(expected) {
        assert_eq!(row, wanted, "{} after {step}", row.id);
    }
}

#[test]
fn all_88_settings_apply_persist_reset_and_revert() {
    let test = "ui::preferences::bridge::outcomes::all_88_settings_apply_persist_reset_and_revert";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let profile = crate::test_dir::new("rex-settings-client-");
    let _app = crate::HostedRex::prepare(profile.path()).unwrap();
    let hub = RexHub::test_offline(|_| {});
    assert!(crate::ui::HUB.set(hub.clone()).is_ok());
    let theme = hub.state.lock().unwrap().active_theme();
    let mut pane = BlockRuntime::new(80, 24, &theme);
    pane.title = "Compiler".into();
    pane.pwd = "/example/Studio".into();
    let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() };
    hub.state.lock().unwrap().blocks.insert(key, Arc::new(olo_sync::Mutex::new(pane)));

    let client = Client { hub: &hub, profile: profile.path() };
    client.edit(Edit::Set { id: id("terminal.typography.size"), value: Value::Number(22.0) });
    client.edit(Edit::Defaults(Scope::All));
    let canonical = client.edit(Edit::BeginEdit);
    assert!(canonical.iter().all(|row| row.available && row.at_default && !row.changed));
    let mut samples = edits().to_vec();
    let mut expected_ids: HashSet<_> = samples.iter().map(|(key, _)| id(key)).collect();
    assert_eq!(expected_ids.len(), 88);
    assert!(expected_ids.insert(otalk::UNDO_LIMIT.into()));
    samples.push(("interface.undo_close.seconds", Value::Number(37.0)));
    assert_eq!(expected_ids, canonical.iter().map(|r| r.id.to_owned()).collect::<HashSet<_>>());

    let base_grid = client.grid();
    let mut expected = canonical.clone();
    for (key, value) in &samples {
        let id = id(key);
        let wanted = expected.iter_mut().find(|r| r.id == id).unwrap();
        assert_ne!(&wanted.value, value, "{id} must change");
        let wrong = if matches!(value, Value::Switch(_)) { Value::Number(1.0) } else { Value::Switch(true) };
        assert!(hub.rt.block_on(submit(Edit::Set { id: id.clone(), value: wrong })).is_err(), "{id}");
        wanted.value = value.clone();
        wanted.at_default = false;
        wanted.changed = true;
        let actual = client.edit(Edit::Set { id, value: value.clone() });
        check(&actual, &expected, key);
    }

    // Revert must return to a nondefault value for every single row.
    for row in &mut expected {
        row.changed = false;
    }
    let edited = client.edit(Edit::BeginEdit);
    check(&edited, &expected, "begin edit");
    assert!(hub.rt.block_on(submit(Edit::Defaults(Scope::Setting(id("remote_hosts.ssh.custom_path"))))).is_err());
    check(&snapshot().unwrap(), &edited, "rejected socket reset");
    assert_eq!(hub::routes::agent(None).as_deref(), Some(Path::new("/example/agent.sock")));
    check_consumers(&client, &base_grid);
    check(&client.edit(Edit::Revert(Scope::All)), &edited, "restore consumer inputs");

    // Reverse order switches back to the system agent before clearing
    // the custom path. Forward order restores the path before the agent.
    for (key, _) in samples.iter().rev() {
        let id = id(key);
        let i = expected.iter().position(|r| r.id == id).unwrap();
        expected[i] = canonical[i].clone();
        expected[i].changed = true;
        check(&client.edit(Edit::Defaults(Scope::Setting(id))), &expected, key);
    }
    assert_eq!(client.grid(), base_grid);
    assert_eq!(hub::routes::agent(None), None);
    assert!(crate::HostedRex::show_window());
    assert_eq!(tab_name(&hub), "Compiler");
    assert_eq!(cursor(&hub), CursorStyle::Block);
    assert!(!diagnostics().contains("keyboard diagnostics"));

    for (key, _) in &samples {
        let id = id(key);
        let i = expected.iter().position(|r| r.id == id).unwrap();
        expected[i] = edited[i].clone();
        check(&client.edit(Edit::Revert(Scope::Setting(id))), &expected, key);
    }
    check(&snapshot().unwrap(), &edited, "all individual reverts");
    check_consumers(&client, &base_grid);
    check(&client.edit(Edit::Revert(Scope::All)), &edited, "all");
    for name in ["Notifications", "Interface", "Themes", "Terminal", "Remote hosts", "Developer"] {
        let scope = Scope::Group(name.into());
        let reset = client.edit(Edit::Defaults(scope.clone()));
        for row in &reset {
            assert_eq!((row.at_default, row.changed), (row.group == name, row.group == name), "{} in {name}", row.id);
        }
        check(&client.edit(Edit::Revert(scope)), &edited, name);
    }
}

fn tab_name(hub: &RexHub) -> String {
    use olo_rex_client::{BlockInfo, LayerView, SessionView, WindowView};
    let block = BlockInfo { block_id: "b".into(), ..Default::default() };
    let layer = LayerView { blocks: vec![block], ..Default::default() };
    let window = WindowView { window_id: "w".into(), layers: vec![layer], ..Default::default() };
    let session = SessionView { session_id: "s".into(), windows: vec![window], ..Default::default() };
    hub::session_tab_names(&hub.state.lock().unwrap(), "local", &session).remove(0)
}

fn diagnostics() -> String {
    let host = hub::HostRuntime::test_connected("local", Default::default());
    crate::ui::windows::diagnostics(&host, otalk::current().developer_mode())
}

fn cursor(hub: &RexHub) -> CursorStyle {
    let active = hub.state.lock().unwrap().active_theme();
    let block = hub.state.lock().unwrap().blocks.values().next().unwrap().clone();
    let mut pane = block.lock().unwrap();
    assert_eq!(pane.current_theme, *active);
    // Ghostty applies the configured default when the application resets
    // the cursor shape. Read the VT render state after that reset.
    pane.terminal.vt_write(b"\x1b[0 q");
    let mut capture = olo_rex_vt::RenderState::new().unwrap();
    capture.update(&pane.terminal).unwrap();
    assert_eq!(capture.colors().palette, active.palette_256());
    capture.cursor().style
}

fn check_consumers(client: &Client<'_>, base: &Metrics) {
    let hub = client.hub;
    let model = otalk::current();
    let native = hub.state.lock().unwrap().settings.clone();
    assert_eq!(native.scheme_choice, SchemeChoice::Dark);
    assert_eq!(native.toolbar_layout, ToolbarLayout::Side);
    assert!(model.right_tabs());
    assert_eq!(native.pane_header_behavior, BarBehavior::Hidden);
    assert!(native.activity_include_idle);
    assert!(!native.notices.blocked && !native.notices.done && !native.notices.failed);
    assert!(!crate::HostedRex::show_window());
    assert_eq!((model.launcher().icon, model.launcher().presence), ("twilight", "menu_bar_only"));
    assert!(diagnostics().contains("keyboard diagnostics"));
    assert!(model.new_quick_switcher());
    assert_eq!(hub::routes::agent(Some("/native".into())).as_deref(), Some(Path::new("/example/agent.sock")));
    assert_eq!(tab_name(hub), "Studio");

    let workspace = crate::workspace::preferences();
    assert_eq!(workspace.confirm, otalk::Confirm::Always);
    assert_eq!(workspace.undo_seconds, 37);
    assert_eq!(workspace.last_tab, otalk::LastTab::CloseSession);
    assert!(workspace.autobalance && workspace.focus_follows_mouse);
    assert_eq!(workspace.default_folder.as_deref(), Some("/example/Studio"));
    assert_eq!(workspace.shell.as_deref(), Some("/example/test-shell"));
    assert_eq!(model.option_key(), otalk::OptionKey::LeftSendsAlt);
    assert!(!model.sequence_hints());
    assert_eq!(model.custom_schemes(), otalk::CustomSchemes::Never);
    assert!(model.recent_paths());

    let colors = hub.state.lock().unwrap().active_theme();
    let look = olo_theme::Palette::light();
    let tint = colors.selection_bg.or(colors.cursor).unwrap_or(colors.foreground);
    assert_eq!(appearance::Bars::new(&model, &colors).ground(&look), olo_theme::mix(look.panel_background, [tint.r, tint.g, tint.b, 255], 0.10));
    assert_eq!(appearance::TabIcons::new(&model, &colors).limit, 5);
    assert!(appearance::border(&model, &colors).is_none());
    assert!(Swipe::mode(&model) == Swipe::Off);
    client.defaults("interface.keyboard_trackpad.use_gestures");
    assert!(Swipe::mode(&otalk::current()) == Swipe::Alt);
    client.defaults("interface.active_panes.active_border");
    assert_eq!(appearance::border(&otalk::current(), &colors), Some(themes::hsla(colors.palette[4]).opacity(0.5)));

    let grid = client.grid();
    assert_eq!(grid.font_family.as_deref(), Some("DejaVu Sans Mono"));
    assert_eq!((grid.size, grid.line_height, grid.char_spacing), (18., 1.5, 2.5));
    assert_eq!((grid.padding, grid.minimum_contrast, grid.bold_is_bright), ((28., 18.), olo_rex_term::settings::MINIMUM_CONTRAST, true));
    let (cols, lines) = grid.grid_size(820., 520., grid.padding);
    let (before_cols, before_lines) = base.grid_size(820., 520., base.padding);
    assert!(cols < before_cols && lines < before_lines);
    let style = &grid.style;
    assert_eq!(style.face.as_deref(), Some("Bold"));
    assert!(!style.bold && style.italic && style.ligatures);
    assert!(!style.synthesize && !style.smoothing);
    assert_eq!(style.fallbacks.as_ref(), ["Noto Sans", "Noto Color Emoji"]);
    assert_eq!(style.cursor, Some(CursorStyle::Bar));
    assert_eq!(cursor(hub), CursorStyle::Bar);
    assert_eq!(style.blink_ms, Some(750));
    assert_eq!(style.cursor_effect, Some((CursorEffect::Comet, Duration::from_millis(200))));
    assert!(style.display_p3 && style.smooth_resize && !style.smooth_scroll);
    assert_eq!((style.selection_fg, style.selection_bg), (SelectionColor::CellBackground, SelectionColor::CellForeground));
    assert!(style.copy_on_select && style.selection_corners);
    assert_eq!((style.inactive_background, style.inactive_content), (0.5, 0.25));
    assert_eq!(style.padding_fill, PaddingFill::Always);
    assert!(!style.program_background && style.terminal_anchor_bottom);

    assert!(model.flag("client.setting.terminal.colors.palette"));
    assert!(!model.flag("client.setting.terminal.colors.contrast"));
    assert_eq!(themes::to_rex_theme_args(&colors).3.len(), 256);
    client.defaults("terminal.colors.palette");
    assert_eq!(client.grid().minimum_contrast, 1.);
    assert_eq!(hub.state.lock().unwrap().active_theme(), colors);
    for (mode, palette) in [("dark", "dracula-dark"), ("light", "classic-light")] {
        client.edit(Edit::Set { id: id("interface.appearance.scheme"), value: Value::Choice(mode.into()) });
        let theme = hub.state.lock().unwrap().active_theme();
        let expected = themes::from_olo_terminal(&olo_theme::looks::terminal(palette).unwrap());
        assert_eq!((theme.name.as_str(), theme.background), (expected.name.as_str(), expected.background));
        let (_, _, _, colors, applied) = themes::to_rex_theme_args(&theme);
        assert_eq!((colors.len(), applied), (256, mode));
        assert_eq!(client.grid().bold_is_bright, mode == "dark");
        assert_eq!(cursor(hub), CursorStyle::Bar);
    }

    use crate::agent::AgentActivity::{Blocked, Done, Error, Working};
    let quiet = model.signals(Some(Blocked));
    assert!(!quiet.tab && !quiet.badge && !quiet.notification && quiet.sound);
    for switch in ["tab_activity", "dock_badge", "system_notifications"] {
        client.defaults(&format!("notifications.activity.{switch}"));
    }
    let notices = otalk::current();
    for (activity, flags, cue) in [
        (Working, (true, true, true, true), "bell"),
        (Blocked, (false, true, false, true), "dialog-warning"),
        (Error, (true, false, true, false), "message-new-instant"),
        (Done, (false, false, false, true), "service-login"),
    ] {
        let route = notices.signals(Some(activity));
        assert_eq!((route.tab, route.badge, route.notification, route.sound), flags);
        assert_eq!(notices.cue(Some(activity)), (cue, 0.25));
    }
    assert!(!notices.signals(None).alert());
    client.defaults("notifications.macos.terminal_notifications");
    let terminal = otalk::current().signals(None);
    assert!(terminal.notification && terminal.sound);
}

// Nondefault inputs for every public settings action. Stage the socket
// path first so the later change to the custom agent can be applied.
fn edits() -> [(&'static str, Value); 88] {
    use Value::{Choice, Number, Status, Switch, Text};
    let rule = |tabs, dock_badge, notifications, sound, name: &str| Status(Channels { tabs, dock_badge, notifications, sound, sound_name: name.into() });
    [
        ("notifications.overview.position", Choice("bottom_left".into())),
        ("notifications.activity.tab_activity", Switch(false)),
        ("notifications.activity.idle_in_activity", Switch(true)),
        ("notifications.activity.system_notifications", Switch(false)),
        ("notifications.activity.dock_badge", Switch(false)),
        ("notifications.activity.sounds", Switch(true)),
        ("notifications.activity.sound_volume", Number(0.25)),
        ("notifications.activity.status_working", rule(true, true, true, true, "tap")),
        ("notifications.activity.status_blocked", rule(false, true, false, true, "warning")),
        ("notifications.activity.status_error", rule(true, false, true, false, "attention")),
        ("notifications.activity.status_done", rule(false, false, false, true, "ready")),
        ("notifications.macos.terminal_notifications", Switch(false)),
        ("interface.appearance.scheme", Choice("dark".into())),
        ("interface.appearance.style", Choice("glass".into())),
        ("interface.appearance.tint", Switch(true)),
        ("interface.toolbar.layout", Choice("right".into())),
        ("interface.toolbar.auto_hide_toolbar", Choice("hidden".into())),
        ("interface.tab_behavior.fill", Switch(true)),
        ("interface.tab_closing.last_tab", Choice("close_session".into())),
        ("interface.undo_close.confirm", Choice("always".into())),
        ("interface.tabs.color", Choice("always".into())),
        ("interface.tabs.shell_icon_theme", Choice("theme".into())),
        ("interface.tabs.count", Number(5.0)),
        ("interface.panes.density", Choice("compact".into())),
        ("interface.panes.headers", Choice("hidden".into())),
        ("interface.window.sidebar_text_size", Number(17.0)),
        ("interface.window.window_width", Switch(false)),
        ("interface.window.sidebar_swipe", Choice("option_swipe".into())),
        ("interface.pane_padding.horizontal", Number(28.0)),
        ("interface.pane_padding.vertical", Number(18.0)),
        ("interface.pane_padding.color", Choice("always".into())),
        ("interface.pane_padding.program_background", Switch(false)),
        ("interface.active_panes.active_border", Switch(false)),
        ("interface.active_panes.active_border_color", Choice("blue".into())),
        ("interface.active_panes.active_border_opacity", Number(0.5)),
        ("interface.active_panes.active_border_animation", Choice("move".into())),
        ("interface.inactive_panes.content_opacity", Number(0.25)),
        ("interface.inactive_panes.surface_opacity", Number(0.5)),
        ("interface.splits_focus.autobalance", Switch(true)),
        ("interface.splits_focus.focus_follows_mouse", Switch(true)),
        ("interface.keyboard_trackpad.use_gestures", Switch(false)),
        ("interface.animation.style", Choice("natural".into())),
        ("interface.app_icon.selection", Choice("twilight".into())),
        ("interface.app_icon.show_app_icon", Choice("menu_bar_only".into())),
        ("interface.launch.show_window", Switch(false)),
        ("themes.light.palette", Text("classic-light".into())),
        ("themes.light.extended_palette", Switch(true)),
        ("themes.dark.palette", Text("dracula-dark".into())),
        ("themes.dark.extended_palette", Switch(true)),
        ("terminal.typography.font", Text("DejaVu Sans Mono".into())),
        ("terminal.typography.size", Number(18.0)),
        ("terminal.typography.style", Text("Bold".into())),
        ("terminal.typography.line_height", Number(1.5)),
        ("terminal.advanced_fonts.character_spacing", Text("2.5".into())),
        ("terminal.advanced_fonts.ligatures", Switch(true)),
        ("terminal.advanced_fonts.bold_italic", Choice("italic_only".into())),
        ("terminal.advanced_fonts.synthesize", Switch(false)),
        ("terminal.advanced_fonts.smoothing", Switch(false)),
        ("terminal.advanced_fonts.fallback_fonts", Text("Noto Sans, Noto Color Emoji".into())),
        ("terminal.colors.contrast", Switch(false)),
        ("terminal.colors.palette", Switch(true)),
        ("terminal.colors.bold_bright", Choice("dark_themes".into())),
        ("terminal.colors.display_p3", Switch(true)),
        ("terminal.cursor.blink", Choice("custom".into())),
        ("terminal.cursor.interval", Number(750.0)),
        ("terminal.cursor.style", Choice("bar".into())),
        ("terminal.cursor.force", Switch(true)),
        ("terminal.cursor.shaders", Switch(true)),
        ("terminal.cursor.shader", Choice("comet".into())),
        ("terminal.keyboard.sequence_hints", Switch(false)),
        ("terminal.keyboard.option", Choice("left_sends_alt".into())),
        ("terminal.scrolling.smooth", Switch(false)),
        ("terminal.resizing.smooth", Switch(true)),
        ("terminal.selection.copy_on_select", Switch(true)),
        ("terminal.selection.play_animation_on_copy", Switch(true)),
        ("terminal.selection.foreground", Choice("cell_background".into())),
        ("terminal.selection.background", Choice("cell_foreground".into())),
        ("terminal.selection.corners", Switch(true)),
        ("terminal.links.custom_schemes", Choice("never".into())),
        ("terminal.path_browser.recent_paths", Switch(true)),
        ("terminal.titles.prefer_generated", Switch(true)),
        ("terminal.new_sessions.default_folder", Text("/example/Studio".into())),
        ("terminal.shell.command", Text("/example/test-shell".into())),
        ("remote_hosts.ssh.custom_path", Text("/example/agent.sock".into())),
        ("remote_hosts.ssh.agent", Choice("custom".into())),
        ("developer.mode.enabled", Switch(true)),
        ("developer.experimental.terminal_anchor", Choice("bottom".into())),
        ("developer.experimental.new_quick_switcher", Switch(true)),
    ]
}
