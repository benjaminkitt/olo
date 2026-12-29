use super::*;
use crate::settings::PADDING;
use olo_rex_term::settings::TermChoices;
use std::{collections::HashSet, fs, os::unix::fs::PermissionsExt};

const SIZE: &str = "client.setting.terminal.typography.size";
const SCHEME: &str = "client.setting.interface.appearance.scheme";
const TABS: &str = "client.setting.interface.toolbar.layout";
const BLOCKED: &str = "client.setting.notifications.activity.status_blocked";
const IDLE: &str = "client.setting.notifications.activity.idle_in_activity";
const LIGHT: &str = "client.setting.themes.light.palette";

#[test]
fn undo_close_is_an_independent_limit_and_old_profiles_keep_the_previous_minute() {
    const TIME: &str = "client.setting.interface.undo_close.seconds";
    let profile = crate::test_dir::new("rex-close-seconds-");
    let native = Settings::default();
    let mut legacy = SettingsModel::from_native(&native);
    legacy.apply("client.setting.interface.undo_close.confirm", &json!({"value":"always"})).unwrap();
    legacy.choices.values.remove(TIME);
    legacy.save(profile.path()).unwrap();
    let mut model = SettingsModel::load(profile.path(), &native).unwrap();
    assert_eq!(model.read(TIME), Some(json!(60.)));
    for n in [0, 1, 37, 600] {
        model.apply(TIME, &json!({"value":n})).unwrap();
        model.save(profile.path()).unwrap();
        model = SettingsModel::load(profile.path(), &native).unwrap();
        assert_eq!(model.read(TIME), Some(json!(f64::from(n))));
        assert_eq!(model.workspace().confirm, Confirm::Always);
    }
    for value in [json!(-1), json!(601), json!(1.5), json!("off")] {
        assert!(model.apply(TIME, &json!({"value":value})).is_err());
        assert_eq!(model.read(TIME), Some(json!(600.)));
    }
    model.apply(TIME, &json!({"reset":true})).unwrap();
    assert_eq!(model.read(TIME), Some(json!(60.)));
}

#[test]
fn every_setting_has_a_unique_id_and_validates_its_arguments() {
    let mut ids = HashSet::new();
    for s in SETTINGS {
        assert!(s.id.starts_with(PREFIX) && ids.insert(s.id));
        let schema = spec(s.id).unwrap();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let old = s.default_value();
        assert!(s.proposed(&old, &json!({"unrelated":true})).is_err());
        assert!(s.proposed(&old, &json!({"value":null})).is_err());
        assert!(s.proposed(&old, &json!([true])).is_err());
        match s.kind {
            Kind::Switch(v) => {
                assert_eq!(s.proposed(&old, &json!({})).unwrap(), !v);
                assert_eq!(s.proposed(&old, &json!({"value":v})).unwrap(), v);
            }
            Kind::Choice(_, options) => {
                assert_eq!(schema["properties"]["value"]["enum"], json!(options));
                for (i, option) in options.iter().enumerate() {
                    assert_eq!(s.proposed(&json!(option), &json!({})).unwrap(), options[(i + 1) % options.len()]);
                    assert_eq!(s.proposed(&old, &json!({"value":option})).unwrap(), *option);
                }
                assert!(s.proposed(&old, &json!({"value":"unknown"})).is_err());
            }
            Kind::Text(_) => {
                assert_eq!(schema["required"], json!(["value"]));
                assert!(s.proposed(&old, &json!({})).is_err());
                assert_eq!(s.proposed(&old, &json!({"value":old})).unwrap(), old);
                assert!(s.proposed(&old, &json!({"value":"bad\nvalue"})).is_err());
            }
            Kind::Number(_, min, max, _) => {
                assert_eq!(schema["minProperties"], 1);
                assert!(s.proposed(&old, &json!({})).is_err());
                assert!(s.proposed(&old, &json!({"increase":1.25})).is_err());
                assert!(s.proposed(&old, &json!({"reset":1})).is_err());
                assert_eq!(s.proposed(&old, &json!({"increase":u64::MAX})).unwrap(), max);
                assert_eq!(s.proposed(&old, &json!({"decrease":u64::MAX})).unwrap(), min);
                assert_eq!(s.proposed(&json!(max), &json!({"reset":true})).unwrap(), old);
            }
            Kind::Status(_) => {
                let off = s.proposed(&old, &json!({"value":false})).unwrap();
                let full = s.proposed(&off, &json!({})).unwrap();
                for name in ["notifications", "sound", "tabs", "dock_badge"] {
                    assert_eq!(full[name], true);
                    assert_eq!(off[name], false);
                }
                assert_eq!(s.proposed(&full, &json!({})).unwrap(), off);
                assert!(s.proposed(&old, &json!({"sound_name":"unknown"})).is_err());
            }
        }
    }
    assert!(ids.remove(UNDO_LIMIT));
    assert_eq!(ids.len(), 88);
    assert!(spec("client.setting.unknown").is_none());
}

#[test]
fn first_launch_copies_old_choices_without_rewriting_the_native_profile() {
    let root = tempfile::tempdir().unwrap();
    let native = root.path().join("rex.json");
    let profile = root.path().join("other");
    let copy = profile.join("rex.json");
    let old = r#"{"toolbar_layout":"RightSidebar","pane_header_behavior":"Hover","font_size":13.5,
        "carried_to_preferences":true,"carried_look_to_preferences":true,"host_helper":false,"keymap_overrides":[],
        "saved_hosts":[{"id":"dev","label":"Build","endpoint":"ssh://dev"}],"host_policies":{"dev":{"allow_ui_remote_control":true}}}"#;
    fs::write(&native, old).unwrap();
    let mut native_settings = Settings::read_profile(&copy, Some(&native));
    assert_eq!(fs::read_to_string(&native).unwrap(), old);
    assert_eq!(fs::read_to_string(&copy).unwrap(), old);
    let mut model = SettingsModel::load(&profile, &native_settings).unwrap();
    assert!(model.right_tabs());
    assert_eq!(model.read("client.setting.interface.panes.headers"), Some(json!("on_hover")));
    model.apply(SIZE, &json!({"increase":2})).unwrap();
    model.toggle_tabs().unwrap();
    model.save(&profile).unwrap();
    assert_eq!(fs::metadata(profile.join("preferences.json")).unwrap().permissions().mode() & 0o777, 0o600);
    fs::write(&native, "{}").unwrap();
    assert_eq!(Settings::read_profile(&copy, Some(&native)).font_size, 13.5);
    let mut reopened = SettingsModel::load(&profile, &Settings::default()).unwrap();
    reopened.toggle_tabs().unwrap();
    assert!(reopened.right_tabs());
    reopened.apply_to(&mut native_settings);
    assert_eq!(native_settings.font_size, 15.5);
    assert!(native_settings.carried_to_preferences && native_settings.carried_look_to_preferences);
    assert!(!native_settings.host_helper);
    assert_eq!(native_settings.saved_hosts[0].id, "dev");
    assert!(native_settings.host_policies.is_empty());
    assert!(!native_settings.policy_for_host("dev", false).allow_ui_remote_control);
    assert_eq!(fs::read_to_string(&native).unwrap(), "{}");
}

#[test]
fn direct_upgrade_keeps_each_header_choice_and_defaults_an_absent_sidebar_size() {
    let headers = "client.setting.interface.panes.headers";
    let sidebar = "client.setting.interface.window.sidebar_text_size";
    for (choice, expected) in [(None, "always_show"), (Some("Always"), "always_show"), (Some("Hidden"), "hidden"), (Some("Hover"), "on_hover")] {
        let root = tempfile::tempdir().unwrap();
        let native = root.path().join("rex.json");
        let profile = root.path().join("terminal");
        let copy = profile.join("rex.json");
        let mut old = json!({"font_size":13.5});
        if let Some(name) = choice {
            old["pane_header_behavior"] = json!(name);
        }
        let original = old.to_string();
        fs::write(&native, &original).unwrap();
        let settings = Settings::read_profile(&copy, Some(&native));
        let mut model = SettingsModel::load(&profile, &settings).unwrap();
        assert_eq!(model.text(headers), expected, "source {choice:?}");
        assert_eq!(model.number(sidebar), olo_kit::style::PLAIN_SIZE);
        assert_eq!(model.number(SIZE), 13.5);
        model.apply(sidebar, &json!({"value":17})).unwrap();
        model.save(&profile).unwrap();

        let fallback = Settings { pane_header_behavior: if expected == "always_show" { BarBehavior::Hidden } else { BarBehavior::Always }, ..Default::default() };
        let saved = SettingsModel::load(&profile, &fallback).unwrap();
        assert_eq!(saved.text(headers), expected, "reopened {choice:?}");
        assert_eq!(saved.number(sidebar), 17.);
        assert_eq!(saved.number(SIZE), 13.5);
        assert_eq!(fs::read_to_string(&native).unwrap(), original);
        assert_eq!(fs::read_to_string(&copy).unwrap(), original);
    }
}

#[test]
fn saved_sidebar_sizes_stay_explicit_until_an_individual_reset() {
    let sidebar = "client.setting.interface.window.sidebar_text_size";
    let spec = setting(sidebar).unwrap();
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("preferences.json");
    let native = Settings::default();
    for version in [1, 2, 3] {
        for size in [None, Some(12.), Some(17.5), Some(32.)] {
            let mut values = json!({(SIZE):14., (TABS):"left"});
            if let Some(size) = size {
                values[sidebar] = json!(size);
            }
            let old = json!({"version":version,"choices":{"values":values}}).to_string();
            fs::write(&file, &old).unwrap();
            let mut model = SettingsModel::load(root.path(), &native).unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), old);
            assert_eq!(model.at_default(spec), size.is_none(), "version {version}, size {size:?}");
            assert_eq!(model.read(sidebar), Some(json!(size.unwrap_or(12.))));
            assert!(!model.changed(sidebar));
            model.apply(sidebar, &json!({"reset":true})).unwrap();
            assert!(model.at_default(spec));
            assert_eq!(model.changed(sidebar), size.is_some());
            model.save(root.path()).unwrap();
            let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert!(saved["choices"]["values"].get(sidebar).is_none());
            let reopened = SettingsModel::load(root.path(), &native).unwrap();
            assert!(reopened.at_default(spec));
            assert_eq!(reopened.number(SIZE), 14.);
            assert_eq!(reopened.text(TABS), "left");
            model.revert(sidebar).unwrap();
            assert_eq!(model.at_default(spec), size.is_none());
            assert_eq!(model.read(sidebar), Some(json!(size.unwrap_or(12.))));
            assert!(!model.changed(sidebar));
        }
    }
}

#[test]
fn picking_the_desktop_sidebar_size_is_still_a_choice() {
    let sidebar = "client.setting.interface.window.sidebar_text_size";
    let spec = setting(sidebar).unwrap();
    let mut model = SettingsModel::from_native(&Settings::default());
    model.apply(sidebar, &json!({"value":olo_kit::style::PLAIN_SIZE})).unwrap();
    assert!(!model.at_default(spec));
    assert!(model.changed(sidebar));
    assert!(model.apply(sidebar, &json!({"reset":"true"})).is_err());
    assert!(!model.at_default(spec));
    assert_eq!(model.defaults(sidebar).unwrap(), [Effect::Layout]);
    assert!(model.at_default(spec));
    assert!(!model.changed(sidebar));
}

#[test]
fn defaults_and_revert_touch_only_the_requested_section() {
    let mut native = Settings { font_size: 16., ..Default::default() };
    native.host_policies.insert("dev".into(), super::super::HostBridgePolicy { allow_open_url: true, ..Default::default() });
    native.notices.minded_subagents = true;
    let mut model = SettingsModel::from_native(&native);
    model.apply(SCHEME, &json!({"value":"dark"})).unwrap();
    model.apply(SIZE, &json!({"value":25})).unwrap();
    model.apply(BLOCKED, &json!({"notifications":false,"tabs":true})).unwrap();
    model.apply(IDLE, &json!({})).unwrap();
    model.apply_to(&mut native);
    assert!(native.activity_include_idle && !native.notices.blocked && native.notices.minded_subagents);
    model.defaults("terminal.typography").unwrap();
    assert_eq!(model.read(SIZE), Some(json!(TEXT_SIZE)));
    model.revert(SIZE).unwrap();
    assert_eq!(model.read(SIZE), Some(json!(16.)));
    assert_eq!(model.read(SCHEME), Some(json!("dark")));
    model.revert("Notifications").unwrap();
    model.apply_to(&mut native);
    assert!(native.notices.blocked && native.notices.minded_subagents && !native.activity_include_idle);
    assert!(native.policy_for_host("dev", false).allow_open_url);
    assert!(!native.policy_for_host("dev", false).allow_ui_remote_control);
    model.begin_edit();
    model.defaults("all").unwrap();
    model.revert("interface").unwrap();
    assert_eq!(model.read(SCHEME), Some(json!("dark")));
    assert!(model.defaults("term").is_err());
}

#[test]
fn spacing_uses_the_measured_cell_or_device_scale_without_changing_old_settings() {
    let mut native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    let id = "client.setting.terminal.advanced_fonts.character_spacing";
    for (value, advance, scale, points) in [("2", 8., 2., 2.), ("2px", 8., 2., 1.), ("25%", 8., 1.5, 2.), ("25%", 16., 1.5, 4.), ("-10%", 10., 1., -1.)] {
        model.apply(id, &json!({"value":value})).unwrap();
        model.apply_to(&mut native);
        assert_eq!(native.pane_style().spacing_unit.points(native.char_spacing(), advance, scale), points);
    }
    let before = model.choices.clone();
    for bad in ["", "3%%", "px", "NaN%", "infpx", "12em", "25px", "-51%", "101%"] {
        assert!(model.apply(id, &json!({"value":bad})).is_err());
    }
    assert_eq!(model.choices, before);
}

#[test]
fn keyboard_and_layout_options_commit_together_or_stay_unchanged() {
    let mut native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    for (key, value) in [
        ("terminal.typography.font", json!("Monospace")),
        ("terminal.typography.line_height", json!(1.2)),
        ("terminal.advanced_fonts.character_spacing", json!("2")),
        ("interface.pane_padding.horizontal", json!(12)),
    ] {
        model.apply(&format!("{PREFIX}{key}"), &json!({"value":value})).unwrap();
    }
    let before = model.choices.clone();
    assert!(model.apply(TABS, &json!({"value":"below"})).is_err());
    assert!(model.apply("client.setting.terminal.advanced_fonts.character_spacing", &json!({"value":"NaN"})).is_err());
    assert!(model.apply("client.setting.terminal.colors.display_p3", &json!({"value":3})).is_err());
    assert_eq!(before, model.choices);
    model.apply_to(&mut native);
    assert_eq!(native.font_family(), Some("Monospace"));
    assert!(native.pane_style().mono_fallback);
    assert!(!Settings::default().pane_style().mono_fallback);
    assert_eq!(native.line_height(), 1.2);
    assert_eq!(native.char_spacing(), 2.);
    assert_eq!(native.padding(), (12., PADDING.1));
    assert_eq!(model.workspace(), WorkspaceSettings::default());
    model.apply("client.setting.interface.undo_close.confirm", &json!({"value":"always"})).unwrap();
    assert_eq!(model.workspace().confirm, Confirm::Always);
}

#[test]
fn cursor_effects_respect_motion_and_stay_scoped_to_the_client_profile() {
    use olo_rex_term::settings::CursorEffect;
    let native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    let shader = "client.setting.terminal.cursor.shader";
    model.apply("client.setting.terminal.cursor.shaders", &json!({"value":true})).unwrap();
    assert!(model.cursor_effect().is_none());
    model.apply("client.setting.interface.animation.style", &json!({"value":"natural"})).unwrap();
    for name in setting(shader).unwrap().choices() {
        model.apply(shader, &json!({"value":name})).unwrap();
        assert!(model.cursor_effect().is_some(), "{name}");
    }
    assert!(model.apply(shader, &json!({"value":"custom"})).is_err());
    model.apply(shader, &json!({"value":"blaze_no_trail"})).unwrap();
    model.apply("client.setting.terminal.colors.display_p3", &json!({"value":true})).unwrap();
    model.apply("client.setting.terminal.resizing.smooth", &json!({"value":true})).unwrap();
    let mut active = native.clone();
    model.apply_to(&mut active);
    let style = active.pane_style();
    assert_eq!(style.cursor_effect, Some((CursorEffect::BlazeNoTrail, std::time::Duration::from_millis(200))));
    assert!(style.display_p3 && style.smooth_resize);
    assert_eq!(style.resize_motion, Some(std::time::Duration::from_millis(200)));
    assert!(!native.pane_style().display_p3 && !native.pane_style().smooth_resize);
    assert_eq!(native.pane_style().resize_motion, None);
    for (mode, duration) in [("off", None), ("snappy", Some(100))] {
        model.apply("client.setting.interface.animation.style", &json!({"value":mode})).unwrap();
        model.apply_to(&mut active);
        assert!(active.pane_style().smooth_resize);
        assert_eq!(active.pane_style().resize_motion, duration.map(std::time::Duration::from_millis));
    }
    model.defaults("terminal").unwrap();
    model.apply_to(&mut active);
    assert_eq!(active.pane_style().cursor_effect, None);
    assert_eq!(active.pane_style().resize_motion, None);
}

#[test]
fn restoring_a_palette_with_the_same_name_still_refreshes_open_panes() {
    let mut model = SettingsModel::from_native(&Settings::default());
    let setting = setting(LIGHT).unwrap();
    let mut colors = olo_rex_vt::TerminalTheme::default();
    colors.name = model.text(LIGHT).into();
    model.choices.palettes.insert(LIGHT.into(), colors.clone());
    model.begin_edit();
    assert!(!model.at_default(setting));
    assert_eq!(model.defaults(LIGHT).unwrap(), vec![Effect::Palette]);
    assert!(model.at_default(setting));
    assert_eq!(model.revert(LIGHT).unwrap(), vec![Effect::Palette]);
    assert_eq!(model.choices.palettes[LIGHT], colors);
    assert!(!model.changed(LIGHT));
}

#[test]
fn platform_choices_are_a_subset_of_the_reference_contract() {
    let id = "client.setting.remote_hosts.ssh.agent";
    let setting = setting(id).unwrap();
    assert_eq!(setting.choices(), &["system", "custom"]);
    let mut model = SettingsModel::from_native(&Settings::default());
    let socket = "client.setting.remote_hosts.ssh.custom_path";
    assert!(model.apply(id, &json!({"value":"custom"})).is_err());
    assert!(model.apply(socket, &json!({"value":"relative.sock"})).is_err());
    model.apply(socket, &json!({"value":"/example/agent.sock"})).unwrap();
    for value in setting.choices() {
        model.apply(id, &json!({"value":value})).unwrap();
        assert_eq!(model.ssh_agent().0, *value);
    }
    assert!(model.apply(id, &json!({"value":"secretive"})).is_err());
    assert_eq!(model.ssh_agent().0, "custom");
    assert!(model.apply(socket, &json!({"value":""})).is_err());
    assert!(model.defaults(socket).is_err());
    assert_eq!(model.ssh_agent().1, Some(std::path::Path::new("/example/agent.sock")));
    model.defaults("remote_hosts.ssh").unwrap();
    assert_eq!(model.ssh_agent(), ("system", None));
}

#[test]
fn an_unconfigured_agent_names_the_missing_provider_without_changing_the_choice() {
    let mut model = SettingsModel::from_native(&Settings::default());
    let agent = "client.setting.remote_hosts.ssh.agent";
    for (id, name) in [("secretive", "Secretive"), ("1password", "1Password"), ("bitwarden", "Bitwarden"), ("yubikey_agent", "YubiKey Agent"), ("gpg_agent", "GnuPG Agent")] {
        let before = model.choices.clone();
        let why = model.apply(agent, &json!({"value":id})).unwrap_err();
        assert!(why.contains(name), "{id}: {why}");
        assert_eq!(model.choices, before);
    }
}

#[test]
fn a_named_agent_survives_restart_without_its_socket_or_a_system_fallback() {
    let native = Settings::default();
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("preferences.json");
    let agent = "client.setting.remote_hosts.ssh.agent";
    let custom = "client.setting.remote_hosts.ssh.custom_path";
    let old = root.path().join("custom.sock");
    let named = root.path().join("missing.sock");
    let mut model = SettingsModel::from_native(&native);
    model.apply(custom, &json!({"value":old})).unwrap();
    model.apply(SIZE, &json!({"value":15})).unwrap();
    model.save(root.path()).unwrap();
    let mut data: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(data["version"], 2);
    assert!(data["choices"].get("agent_sockets").is_none());
    data["version"] = json!(3);
    data["choices"]["values"][agent] = json!("bitwarden");
    data["choices"]["agent_sockets"] = json!({"bitwarden":named});
    fs::write(&file, data.to_string()).unwrap();
    let mut saved = SettingsModel::load(root.path(), &native).unwrap();
    assert_eq!(saved.ssh_agent(), ("bitwarden", Some(named.as_path())));
    assert_eq!(olo_rex_client::ssh::resolve_agent_socket(saved.ssh_agent().1), Some(named.clone()));
    assert_eq!(saved.read(custom), Some(json!(old)));
    assert_eq!(saved.read(SIZE), model.read(SIZE));
    saved.apply(agent, &json!({"value":"custom"})).unwrap();
    assert_eq!(saved.ssh_agent(), ("custom", Some(old.as_path())));
    let failed = saved.apply(agent, &json!({"value":"bitwarden"})).unwrap_err();
    assert!(failed.contains("Bitwarden") && !failed.contains("missing.sock"));
    assert_eq!(saved.ssh_agent(), ("custom", Some(old.as_path())));
    saved.revert("remote_hosts.ssh").unwrap();
    assert_eq!(saved.ssh_agent(), ("bitwarden", Some(named.as_path())));
    saved.save(root.path()).unwrap();
    let restored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(restored, data);
}

#[test]
fn named_socket_edits_migrate_old_profiles_and_preserve_the_custom_choice() {
    use agents::{AGENT, PROVIDERS, SOCKET};
    use std::os::unix::net::UnixDatagram;

    let dir = crate::test_dir::with_limit("rex-paths-", 86);
    let native = Settings::default();
    let file = dir.path().join("preferences.json");
    let read = || serde_json::from_slice::<Value>(&fs::read(&file).unwrap()).unwrap();
    let custom = dir.path().join("custom.sock");
    let plain = dir.path().join("text");
    fs::write(&plain, []).unwrap();
    let mut original = SettingsModel::from_native(&native);
    original.apply(SIZE, &json!({"value":17})).unwrap();
    original.apply(LIGHT, &json!({"value":"1=#0a2179"})).unwrap();
    original.apply(SOCKET, &json!({"value":custom})).unwrap();
    original.apply(AGENT, &json!({"value":"custom"})).unwrap();
    original.save(dir.path()).unwrap();
    let mut legacy = read();
    for (key, _) in PROVIDERS {
        // Leave just the filesystem node. No process listens on it.
        drop(UnixDatagram::bind(dir.path().join(key)).unwrap());
    }
    for version in [1, 2] {
        legacy["version"] = json!(version);
        fs::write(&file, legacy.to_string()).unwrap();
        let mut model = SettingsModel::load(dir.path(), &native).unwrap();
        assert_eq!(model.ssh_agent(), ("custom", Some(custom.as_path())));
        let baseline = model.choices.clone();
        assert_eq!(model.choices_for(setting(AGENT).unwrap()), ["system", "custom"]);
        for (key, label) in PROVIDERS {
            let path = dir.path().join(key);
            assert!(model.save_socket(key, plain.to_str().unwrap()).unwrap_err().contains(label));
            assert!(model.save_socket(key, "relative").is_err());
            model.save_socket(key, path.to_str().unwrap()).unwrap();
            assert_eq!(model.ssh_agent(), ("custom", Some(custom.as_path())));
        }
        assert_eq!(model.choices_for(setting(AGENT).unwrap()), ["system", "1password", "bitwarden", "yubikey_agent", "gpg_agent", "custom"]);
        model.apply(AGENT, &json!({})).unwrap();
        assert_eq!(model.text(AGENT), "system");
        for (key, _) in PROVIDERS {
            model.apply(AGENT, &json!({})).unwrap();
            let path = dir.path().join(key);
            assert_eq!(model.ssh_agent(), (key, Some(path.as_path())));
            assert!(model.save_socket(key, "").is_err());
            assert!(model.reset_socket(key, false).is_err());
            assert_eq!(model.read(SOCKET), Some(json!(custom)));
        }
        model.save(dir.path()).unwrap();
        assert_eq!(read()["version"], 3);
        let mut reopened = SettingsModel::load(dir.path(), &native).unwrap();
        assert_eq!(reopened.choices, model.choices);
        reopened.reset_socket("bitwarden", false).unwrap();
        assert_eq!(reopened.socket_buttons(Some("bitwarden")), (false, true));
        assert_eq!(reopened.choices_for(setting(AGENT).unwrap()), ["system", "1password", "yubikey_agent", "gpg_agent", "custom"]);
        reopened.reset_socket("bitwarden", true).unwrap();
        assert_eq!(reopened.choices, model.choices);
        reopened.defaults(SOCKET).unwrap();
        reopened.apply(AGENT, &json!({})).unwrap();
        assert_eq!(reopened.text(AGENT), "system");
        reopened.defaults("remote_hosts.ssh").unwrap();
        assert!(reopened.choices.agent_sockets.is_empty());
        reopened.revert("Remote hosts").unwrap();
        assert_eq!(reopened.choices, model.choices);
        model.revert("remote_hosts.ssh").unwrap();
        assert_eq!(model.choices, baseline);
        model.save(dir.path()).unwrap();
        assert_eq!(read()["version"], 2);
        assert!(read()["choices"].get("agent_sockets").is_none());
        assert_eq!(SettingsModel::load(dir.path(), &native).unwrap().choices, baseline);
    }
}

#[test]
fn invalid_provider_maps_leave_the_original_profile_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("preferences.json");
    let token = agents::AGENT;
    let valid = dir.path().join("unavailable.sock");
    for (version, choice, paths) in [
        (1, "system", json!({"bitwarden":valid})),
        (2, "system", json!({"bitwarden":valid})),
        (3, "system", json!({"secretive":valid})),
        (3, "system", json!({"custom":valid})),
        (3, "system", json!({"system":valid})),
        (3, "system", json!({"gpg_agent":""})),
        (3, "system", json!({"bitwarden":"relative"})),
        (3, "system", json!({"bitwarden":"/control\n"})),
        (3, "system", json!({"bitwarden":format!("/{}", "x".repeat(4096))})),
        (3, "1password", json!({"bitwarden":valid})),
    ] {
        let bytes = json!({"version":version, "choices":{"values":{(token):choice}, "agent_sockets":paths}}).to_string();
        fs::write(&file, &bytes).unwrap();
        assert!(SettingsModel::load(dir.path(), &Settings::default()).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), bytes);
    }
}

#[test]
fn smoothing_and_synthesis_are_scoped_to_the_alternate_profile() {
    let native = Settings::default();
    let mut alternate = native.clone();
    let mut model = SettingsModel::from_native(&native);
    model.apply("client.setting.terminal.advanced_fonts.synthesize", &json!({"value":true})).unwrap();
    model.apply("client.setting.terminal.advanced_fonts.smoothing", &json!({"value":false})).unwrap();
    model.apply_to(&mut alternate);
    assert!(alternate.pane_style().synthesize && !alternate.pane_style().smoothing);
    assert!(!native.pane_style().synthesize && native.pane_style().smoothing);
    model.revert("terminal.advanced_fonts").unwrap();
    model.apply_to(&mut alternate);
    assert!(alternate.pane_style().smoothing);
}

#[test]
fn forcing_text_keeps_the_indexed_palette_and_the_manual_contrast_choice() {
    let force = "client.setting.terminal.colors.palette";
    let contrast = "client.setting.terminal.colors.contrast";
    let mut native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    assert!(!model.flag(force));
    model.apply(contrast, &json!({"value":false})).unwrap();
    model.apply(LIGHT, &json!({"value":"41=#cb2f8e"})).unwrap();
    let look = olo_theme::Palette::light();
    let palette = model.preview(&native, &look);
    assert_eq!(palette.palette[41].to_hex(), "#cb2f8e");
    for on in [true, false] {
        model.apply(force, &json!({"value":on})).unwrap();
        model.apply_to(&mut native);
        assert_eq!(model.preview(&native, &look), palette);
        assert!(!model.flag(contrast));
        assert_eq!(native.minimum_contrast(), if on { olo_rex_term::settings::MINIMUM_CONTRAST } else { 1. });
    }
}

#[test]
fn old_profiles_keep_the_session_folder_and_path_history_choice_on_upgrade() {
    const FOLDER: &str = "client.setting.terminal.new_sessions.default_folder";
    const RECENT: &str = "client.setting.terminal.path_browser.recent_paths";
    let native = Settings::default();
    for version in [1, 2, 3] {
        for (folder, keep) in [(None, false), (Some("/work/Jo's 資料"), true)] {
            let root = tempfile::tempdir().unwrap();
            let mut values = json!({});
            if let Some(path) = folder {
                values[FOLDER] = json!(path);
                values[RECENT] = json!(keep);
            }
            let file = root.path().join("preferences.json");
            fs::write(&file, json!({"version":version,"choices":{"values":values}}).to_string()).unwrap();
            let mut model = SettingsModel::load(root.path(), &native).unwrap();
            assert_eq!(model.workspace().default_folder.as_deref(), folder);
            assert_eq!(model.recent_paths(), keep);
            model.defaults(FOLDER).unwrap();
            assert!(model.workspace().default_folder.is_none());
            assert_eq!(model.recent_paths(), keep);
            model.revert(FOLDER).unwrap();
            model.save(root.path()).unwrap();
            let reopened = SettingsModel::load(root.path(), &native).unwrap();
            assert_eq!(reopened.workspace().default_folder.as_deref(), folder);
            assert_eq!(reopened.recent_paths(), keep);
        }
    }
}

#[test]
fn the_old_indexed_palette_switch_does_not_force_text_after_upgrade() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("preferences.json");
    let key = "client.setting.terminal.colors.palette";
    let native = Settings::default();
    let mut original = SettingsModel::from_native(&native);
    original.apply(LIGHT, &json!({"value":"255=#4499ff"})).unwrap();
    original.save(root.path()).unwrap();
    let mut previous: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    previous["version"] = json!(1);
    for old in [true, false] {
        previous["choices"]["values"][key] = json!(old);
        fs::write(&file, previous.to_string()).unwrap();
        let mut current = SettingsModel::load(root.path(), &native).unwrap();
        assert!(!current.flag(key));
        assert_eq!(current.choices.palettes, original.choices.palettes);
        assert_eq!(fs::read_to_string(&file).unwrap(), previous.to_string());
        current.apply(key, &json!({"value":true})).unwrap();
        current.save(root.path()).unwrap();
        let reopened = SettingsModel::load(root.path(), &native).unwrap();
        assert!(reopened.flag(key));
        assert_eq!(reopened.choices, current.choices);
    }
    previous["choices"]["values"][key] = json!("on");
    fs::write(&file, previous.to_string()).unwrap();
    assert!(SettingsModel::load(root.path(), &native).is_err());
}

#[test]
fn invalid_or_newer_profiles_are_never_replaced() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("preferences.json");
    for bytes in ["{", r#"{"version":99,"choices":{"values":{}}}"#, r#"{"version":1,"choices":{"values":{"client.setting.terminal.typography.size":"large"}}}"#] {
        fs::write(&path, bytes).unwrap();
        assert!(SettingsModel::load(root.path(), &Settings::default()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    }
}

#[test]
fn setup_colors_match_the_selected_palettes_without_saving_or_changing_the_scheme() {
    let dir = tempfile::tempdir().unwrap();
    let mut model = SettingsModel::from_native(&Settings::default());
    for (name, ink, paper) in [("Light", "#173c5c", "#f2f4f8"), ("Dark", "#d2eeff", "#243647")] {
        let path = dir.path().join(name);
        fs::write(&path, format!("background = {paper}\nforeground = {ink}")).unwrap();
        model.import_theme(&path).unwrap();
        fs::remove_file(path).unwrap();
    }
    let before = model.choices.clone();
    assert_eq!(model.sample_colors(&olo_theme::Palette::light()), [["#173c5c", "#f2f4f8"], ["#d2eeff", "#243647"]]);
    assert!(model.choices == before);
    assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[test]
fn theme_edits_preview_revert_and_survive_without_the_file() {
    let root = tempfile::tempdir().unwrap();
    let native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    let path = root.path().join("Day");
    fs::write(&path, "background = #ffffff\nforeground = #111111\npalette = 41=#ff0011").unwrap();
    model.import_theme(&path).unwrap();
    let light = olo_theme::Palette::light();
    let original = model.preview(&native, &light);
    assert_eq!(original.palette[41], olo_rex_vt::Rgb::new(255, 0, 17));
    assert!(original.extended_palette);
    model.begin_edit();
    model.apply(LIGHT, &json!({"value":"1=#aabbcc"})).unwrap();
    assert_eq!(model.preview(&native, &light).palette[1], olo_rex_vt::Rgb::new(170, 187, 204));
    model.revert("themes.light").unwrap();
    assert_eq!(model.preview(&native, &light), original);
    fs::write(&path, "not a theme").unwrap();
    assert!(model.import_theme(&path).is_err());
    assert_eq!(model.preview(&native, &light), original);
    model.save(root.path()).unwrap();
    fs::remove_file(path).unwrap();
    let restored = SettingsModel::load(root.path(), &native).unwrap();
    assert_eq!(restored.preview(&native, &light), original);
}

#[test]
fn editing_a_shell_command_checks_plain_quotes_without_rejecting_an_old_profile() {
    const COMMAND: &str = "client.setting.terminal.shell.command";
    let root = tempfile::tempdir().unwrap();
    let native = Settings::default();
    let mut model = SettingsModel::from_native(&native);
    let legacy = "exec '/old shell";
    model.choices.values.insert(COMMAND.into(), json!(legacy));
    model.save(root.path()).unwrap();
    let mut restored = SettingsModel::load(root.path(), &native).unwrap();
    for malformed in ["exec '/bin/bash", r#"exec "/new shell"#, r#"tool "a\""#, "tool 'a|b"] {
        let error = restored.apply(COMMAND, &json!({"value":malformed})).unwrap_err();
        assert_eq!(error, "Check the quotes and backslashes in the shell command.");
        assert_eq!(restored.read(COMMAND), Some(json!(legacy)));
    }
    for valid in [
        r#"exec "/new shell" 'a " test'"#,
        r"tool arg\ with\ spaces don\'t",
        r#"tool "a\"b" 'a\b' "\\""#,
        r"tool tail\",
        "exec /bin/sh # a user's shell",
        r#"exec "$HOME/bin/terminal" "$(printf '%s' "$TITLE")""#,
        "test -d /tmp && exec /bin/sh || exit 1",
        "case x in x) exec /bin/sh ;; esac",
        "exec '/home/测试 用户/shell' ''",
        "",
    ] {
        restored.apply(COMMAND, &json!({"value":valid})).unwrap();
        assert_eq!(restored.read(COMMAND), Some(json!(valid)));
    }
}
