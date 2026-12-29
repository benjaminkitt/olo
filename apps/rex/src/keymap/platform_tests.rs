use super::*;
use crate::keymap::{KeyMatch, WorkspaceKey};
use olo_kit::{KeyDownEvent, Keystroke};
use olo_protocol::Platform;

fn extra(action: &str, keys: &str, profile: &str) -> WorkspaceKey {
    WorkspaceKey { action: action.into(), keys: keys.into(), profile: profile.into(), platform: "mac".into(), ..Default::default() }
}

fn alternatives() -> WorkspaceKeys {
    WorkspaceKeys::parse(vec![
        WorkspaceKey { platform: String::new(), ..extra("client.find.previous", "alt+cmd+g", "rex.find-previous") },
        WorkspaceKey { platform: String::new(), ..extra("terminal.copy_mode", "alt+cmd+c", "rex.copy-mode") },
        extra("client.find.previous", "shift+cmd+g", "rex.find-previous"),
        extra("pane.copy_mode.enter", "shift+cmd+c", "rex.copy-mode"),
        extra("pane.split.down", "shift+cmd+d", "rex.split-down"),
        extra("pane.split.auto", "cmd+enter", "rex.split-to-fit"),
    ])
    .unwrap()
}

fn mac() -> KeyboardProfile {
    KeyboardProfile::builtin(Platform::Mac)
}

fn binding(keys: &str, action: &str, source: &str) -> KeymapBinding {
    KeymapBinding { keys: vec![keys.into()], action: action.into(), source: Some(source.into()), ..Default::default() }
}

fn event(keys: &str) -> KeyDownEvent {
    KeyDownEvent { keystroke: Keystroke::parse(keys).unwrap(), is_held: false }
}

#[test]
fn platform_keys_supplement_native_keys_on_only_the_named_profile() {
    let layout = alternatives();
    for platform in Platform::ALL {
        let profile = KeyboardProfile::builtin(platform);
        let request = Request::with_workspace(&profile, olo_kit_base::keys::generation(), Some(&layout));
        let desktop = &request.layers[0].bindings;
        assert!(desktop.iter().any(|b| b.action == "client.find.previous"));
        assert!(desktop.iter().any(|b| b.action == "terminal.copy_mode"));
        if platform != Platform::Mac {
            assert_eq!(request.layers.len(), 1);
            continue;
        }
        let extras = &request.layers[1];
        assert_eq!(extras.bindings.len(), 4);
        let mut received = extras.bindings.clone();
        for row in &mut received {
            row.source = Some(extras.name.clone());
        }
        let mut engine = KeymapEngine::new(&received, &[], &[]);
        engine.use_desktop(&request.resolved(&received));
        for (key, id) in [("cmd-shift-g", "client.find.previous"), ("cmd-shift-c", "pane.copy_mode.enter"), ("cmd-shift-d", "pane.split.down"), ("cmd-enter", "pane.split.auto")] {
            assert!(matches!(engine.handle_key(&event(key).keystroke, false), KeyMatch::Execute { action, .. } if action == id), "{key}");
        }
        for key in ["cmd-g", "cmd-c", "ctrl-shift-g", "ctrl-shift-c"] {
            assert!(matches!(engine.handle_key(&event(key).keystroke, false), KeyMatch::Passthrough), "{key}");
        }
    }
    let mut profile = mac();
    profile.command_key = CommandKey::Control;
    assert!(layout.authored(&profile).is_empty());
}

#[test]
fn shared_window_and_tab_shortcuts_keep_the_rex_action_and_respect_edits() {
    for (key, event_name, owner, shared, action) in [
        ("shift+cmd+w", "cmd-shift-w", "app.close", "app.close-window", "client.window.close"),
        ("shift+cmd+[", "cmd-shift-[", "rex.prev-tab", "app.previous-tab", "client.tab.previous"),
        ("shift+cmd+]", "cmd-shift-]", "rex.next-tab", "app.next-tab", "client.tab.next"),
    ] {
        let layout = WorkspaceKeys::parse(vec![extra(action, key, owner)]).unwrap();
        let request = Request::with_workspace(&mac(), olo_kit_base::keys::generation(), Some(&layout));
        let extras = request.layers.last().unwrap();
        let mut received = extras.bindings.clone();
        for row in &mut received {
            row.source = Some(extras.name.clone());
        }
        let mut engine = KeymapEngine::new(&received, &[], &[]);
        engine.use_desktop(&request.resolved(&received));
        assert!(matches!(engine.handle_key(&event(event_name).keystroke, false), KeyMatch::Execute { action: actual, .. } if actual == action), "{key}");
        if owner == "app.close" {
            let mut menus = [Menu::new("Rex").item("Close Window", "close")];
            engine.apply_desktop(&mut menus);
            let item = menus[0].find_action("close").unwrap();
            let expected = "Shift+Cmd+W".parse::<Chord>().unwrap().label_in(&mac());
            assert_eq!(item.keys.as_ref().map(ToString::to_string), Some(expected));
            assert!(item.shortcut.is_none());
        }
        for id in [owner, shared] {
            for keys in [vec![], vec!["Cmd+F8".into()]] {
                let mut profile = mac();
                profile.shortcuts.insert(id.into(), keys);
                assert!(layout.authored(&profile).is_empty(), "{id}");
            }
        }
        let unrelated = WorkspaceKeys::parse(vec![extra("pane.zoom", key, owner)]).unwrap();
        assert!(unrelated.authored(&mac()).is_empty(), "{key}");
    }
}

#[test]
fn edited_duals_and_other_commands_keep_their_prefixes() {
    let mut profile = mac();
    let layout = alternatives();
    profile.shortcuts.insert("rex.copy-mode".into(), vec![]);
    profile.shortcuts.insert("rex.find-previous".into(), vec!["Cmd+F8".into()]);
    profile.shortcuts.insert("rex.new-tab".into(), vec!["Shift+Cmd+D J".into()]);
    profile.shortcuts.insert("app.open".into(), vec!["Cmd+Return".into()]);
    let request = Request::with_workspace(&profile, 0, Some(&layout));
    assert_eq!(request.layers.len(), 1);
    assert!(request.layers[0].bindings.iter().any(|b| b.action == "client.find.previous" && b.keys == ["cmd+f8"]));
    assert!(!request.layers[0].bindings.iter().any(|b| b.action == "terminal.copy_mode"));
    let mut profile = mac();
    profile.shortcuts.insert("app.find-previous".into(), vec![]);
    profile.shortcuts.insert("overview".into(), vec!["Shift+Cmd+C X".into()]);
    assert_eq!(layout.authored(&profile).len(), 2);
    let layout = WorkspaceKeys::parse(vec![
        extra("pane.zoom", "cmd+d", ""),
        extra("pane.zoom", "cmd+space", ""),
        extra("pane.zoom", "cmd+v", ""),
        extra("pane.zoom", "shift+cmd+g", ""),
        extra("pane.zoom", "shift+cmd+c", ""),
        WorkspaceKey { platform: String::new(), ..extra("client.sidebar.toggle", "shift+cmd+c>v", "") },
    ])
    .unwrap();
    let saved = layout.authored(&mac());
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].keys, ["shift+cmd+c", "v"]);
}

#[test]
fn bad_platform_additions_leave_the_last_accepted_keymap_in_place() {
    let mut slot = Some(std::sync::Arc::new(alternatives()));
    let old = slot.clone().unwrap();
    for row in [
        extra("pane.zoom", "x", ""),
        extra("pane.zoom", "shift+x", ""),
        extra("pane.zoom", "cmd+k>x", ""),
        extra("pane.zoom", "cmd+x", "tracker.new"),
        extra("pane.zoom", "cmd+x", "missing"),
        WorkspaceKey { platform: "Unknown".into(), ..extra("pane.zoom", "cmd+x", "") },
    ] {
        assert!(WorkspaceKeys::replace(&mut slot, vec![row]).is_err());
        assert!(std::sync::Arc::ptr_eq(slot.as_ref().unwrap(), &old));
    }
}

#[test]
fn disabled_and_replaced_defaults_never_preempt_a_script_or_the_copy_cursor() {
    let layout = alternatives();
    let now = olo_kit_base::keys::generation();
    let request = Request::with_workspace(&mac(), now, Some(&layout));
    let extras = &request.layers[1];
    let mut received = vec![binding("shift+cmd+c>x", "pane.zoom", "init.lua"), binding("shift+cmd+d", "client.tab.next", "olo-user")];
    for b in extras.bindings.iter().filter(|b| b.action != "client.find.previous") {
        received.push(KeymapBinding { source: Some(extras.name.clone()), ..b.clone() });
    }
    let mut engine = KeymapEngine::new(&received, &[], &[]);
    engine.use_desktop(&request.resolved(&received));
    assert!(matches!(engine.handle_key(&event("cmd-shift-g").keystroke, false), KeyMatch::Passthrough));
    assert!(matches!(engine.copy_key(&event("cmd-shift-c"), false, None), KeyMatch::Passthrough));
    assert!(matches!(engine.handle_key(&event("cmd-shift-c").keystroke, false), KeyMatch::Pending));
    assert!(matches!(engine.handle_key(&event("x").keystroke, false), KeyMatch::Execute { action, .. } if action == "pane.zoom"));
    assert!(matches!(engine.handle_key(&event("cmd-shift-d").keystroke, false), KeyMatch::Execute { action, .. } if action == "client.tab.next"));
    let stale = Request::with_workspace(&mac(), now.wrapping_sub(1), Some(&layout));
    engine.use_desktop(&stale.resolved(&received));
    assert!(matches!(engine.handle_key(&event("cmd-enter").keystroke, false), KeyMatch::Passthrough));
    assert!(matches!(engine.handle_key(&event("cmd-shift-d").keystroke, false), KeyMatch::Execute { action, .. } if action == "client.tab.next"));
}

#[test]
fn only_a_terminal_designation_for_the_host_changes_its_shortcuts() {
    use crate::alternate::{apply_terminal_keys, keyboard_generation};
    let home = crate::test_dir::new("rex-designation-");
    let name = "keymap::desktop::platform_tests::only_a_terminal_designation_for_the_host_changes_its_shortcuts";
    if olo_kit::lint::own_program_with(name, |cmd| {
        cmd.env_clear().env("OLO_HEADLESS", "1");
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            cmd.env("LD_LIBRARY_PATH", path);
        }
        for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            cmd.env(key, home.path());
        }
    })
    .is_some()
    {
        return;
    }
    let profile = crate::test_dir::new("rex-designation-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    olo_kit_base::keys::set_app_id("olo.otalk.example");
    assert!(!apply_terminal_keys(&["olo.rex".into(), "olo.otalk.other".into()]));
    let layout = alternatives();
    let initial = keyboard_generation();
    let request = Request::with_workspace(&mac(), initial, Some(&layout));
    let received = [binding("cmd+enter", "pane.split.auto", "olo-workspace")];
    let mut engine = KeymapEngine::new(&received, &[], &[]);
    engine.use_desktop(&request.resolved(&received));
    assert!(matches!(engine.handle_key(&event("ctrl-enter").keystroke, true), KeyMatch::Execute { .. }));
    assert!(apply_terminal_keys(&["olo.otalk.example".into()]));
    let raw = keyboard_generation();
    assert_ne!(raw, initial);
    assert!(!apply_terminal_keys(&["olo.otalk.example".into(), "olo.terminal".into()]));
    assert_eq!(keyboard_generation(), raw);
    assert!(!crate::keymap::keys::keep_shift(true));
    assert!(matches!(engine.handle_key(&event("ctrl-shift-enter").keystroke, true), KeyMatch::Passthrough));
    let current = Request::with_workspace(&mac(), raw, Some(&layout));
    assert_eq!(current.layers.len(), 1);
    assert!(current.layers[0].bindings.iter().any(|b| b.action == "terminal.copy_mode"));
    assert!(apply_terminal_keys(&[]));
    assert_ne!(keyboard_generation(), raw);
    assert!(crate::keymap::keys::keep_shift(true));
    assert_eq!(layout.authored(&mac()).len(), 4);
}
