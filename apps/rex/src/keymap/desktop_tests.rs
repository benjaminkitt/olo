use super::super::WorkspaceKey;
use super::*;
use olo_protocol::Platform;

#[test]
fn setup_hints_follow_remaps_and_skip_ambiguous_or_stale_bindings() {
    let mut profile = KeyboardProfile::builtin(Platform::Mac);
    let id = "client.palette.toggle";
    let bind = |keys: &str| KeymapBinding { action: id.into(), keys: vec![keys.into()], ..Default::default() };
    let mut map = KeymapEngine::new(&[bind("ctrl+f8")], &[], &[]);
    let key = |name: &str| name.parse::<Chord>().unwrap().label_in(&profile);
    assert_eq!(map.shortcut_label(id, &profile), Some(key("Ctrl+F8")));
    let before = map.generation;
    map.rebuild(&[bind("ctrl+f7")], &[], &[]);
    assert_ne!(map.generation, before);
    assert_eq!(map.shortcut_label(id, &profile), Some(key("Ctrl+F7")));
    map.rebuild(&[bind("ctrl+f7"), bind("ctrl+f7>d")], &[], &[]);
    assert_eq!(map.shortcut_label(id, &profile), None);
    map.rebuild(&[bind("select/ctrl+f7")], &[], &[]);
    assert_eq!(map.shortcut_label(id, &profile), None);
    map.rebuild(&[bind("ctrl+f7")], &[], &[]);
    profile.shortcuts.insert("toggle-deskbar".into(), vec!["Ctrl+F7".to_owned()]);
    assert_eq!(map.shortcut_label(id, &profile), None);
    profile.shortcuts.clear();
    map.use_desktop(&Desktop { generation: Some(u64::MAX), ..Default::default() });
    assert_eq!(map.shortcut_label(id, &profile), None);
    map.rebuild(&[], &[], &[]);
    assert_eq!(map.shortcut_label(id, &profile), None);
}

#[test]
fn defaults_use_the_local_profile_and_keep_private_shortcuts_off_other_hosts() {
    let conflicting = KeymapLayer { name: LAYER.into(), ..Default::default() };
    assert!(!wants_defaults(false, true, 75, &[]));
    assert!(!wants_defaults(true, false, 75, &[]));
    assert!(!wants_defaults(true, true, 19, &[]));
    assert!(!wants_defaults(true, true, 31, &[conflicting]));
    assert!(wants_defaults(true, true, 31, &[]));
    for (platform, right, down) in [(Platform::Mac, "cmd+d", "alt+cmd+d"), (Platform::Windows, "ctrl+shift+d", "ctrl+shift+e"), (Platform::Beos, "cmd+d", "cmd+e")] {
        let req = Request::with_workspace(&KeyboardProfile::builtin(platform), 0, None);
        let find = |action: &str| req.layers[0].bindings.iter().find(|b| b.action == action).unwrap();
        assert_eq!(find("pane.split.right").keys, [right]);
        assert_eq!(find("pane.split.down").keys, [down]);
        assert!(req.layers[0].bindings.iter().all(|b| super::super::decode_action(&b.action, b.args.clone()).is_ok()));
        assert!(req.layers[0].bindings.iter().any(|b| b.action == "client.tab.goto" && b.args == Some(json!({"index":9}))));
    }
}

#[test]
fn removing_one_default_keeps_its_siblings_and_leaves_menu_dispatch_in_the_kit() {
    let request = Request::with_workspace(&KeyboardProfile::builtin(Platform::Mac), 5, None);
    let bindings: Vec<_> = request.layers[0].bindings.iter().filter(|b| b.args != Some(json!({"index":3}))).cloned().map(|b| KeymapBinding { source: Some(LAYER.into()), ..b }).collect();
    let desktop = request.resolved(&bindings);
    assert_eq!(desktop.removed, ["window.select_3"]);
    let mut engine = KeymapEngine::new(&bindings, &[], &[]);
    engine.use_desktop(&desktop);
    assert!(engine.is_empty());
    let e = olo_kit::KeyDownEvent { keystroke: olo_kit::Keystroke::parse("cmd-d").unwrap(), is_held: false };
    assert!(matches!(engine.handle_event(&e, false, None, Some("terminal"), |_, _| true), super::super::KeyMatch::Passthrough));
}

fn declared(action: &str, keys: &str, profile: &str) -> WorkspaceKey {
    WorkspaceKey { action: action.into(), keys: keys.into(), profile: profile.into(), ..Default::default() }
}

fn resolved(request: &Request, drop_key: &str) -> Vec<KeymapBinding> {
    request
        .layers
        .iter()
        .rev()
        .flat_map(|layer| layer.bindings.iter().rev().filter(move |b| b.keys != [drop_key]).cloned().map(move |b| KeymapBinding { source: Some(layer.name.clone()), ..b }))
        .collect()
}

#[test]
fn rex_can_remove_the_tab_chords_separately_from_menu_shortcuts() {
    let rows = WorkspaceKeys::parse(vec![
        declared("client.tab.next", "ctrl+tab", "next-tab"),
        declared("client.tab.previous", "ctrl+shift+tab", "previous-tab"),
        declared("client.tab.next", "alt+cmd+]", "rex.next-tab"),
        declared("client.tab.previous", "alt+cmd+[", "rex.prev-tab"),
    ])
    .unwrap();
    let request = Request::with_workspace(&KeyboardProfile::builtin(Platform::Mac), olo_kit_base::keys::generation(), Some(&rows));
    let all = resolved(&request, "");
    for (step, command, chord) in [(1, "client.tab.next", "ctrl+tab"), (-1, "client.tab.previous", "ctrl+shift+tab")] {
        assert!(all.iter().any(|b| b.action == command && b.keys == [chord]));
        let remaining = resolved(&request, chord);
        assert!(remaining.iter().any(|b| b.action == command));
        let mut engine = KeymapEngine::new(&remaining, &[], &[]);
        engine.use_desktop(&request.resolved(&remaining));
        assert!(engine.tab_removed(step));
        assert!(!engine.tab_removed(-step));
        assert!(!engine.desktop.removed.contains(&"window.next"));
        assert!(!engine.desktop.removed.contains(&"window.previous"));
        engine.use_desktop(&request.resolved(&all));
        assert!(!engine.tab_removed(step));
        engine.use_desktop(&Desktop::default());
        assert!(!engine.tab_removed(step));
    }
}

#[test]
fn changing_a_workspace_key_replaces_the_default_but_respects_keyboard_preferences() {
    let rows = WorkspaceKeys::parse(vec![declared("pane.split.right", "cmd+d", "rex.split-right"), declared("client.sidebar.toggle", "ctrl+b>v", "rex.sidebar")]).unwrap();
    let mut profile = KeyboardProfile::builtin(Platform::Windows);
    let request = Request::with_workspace(&profile, 7, Some(&rows));
    let bindings = resolved(&request, "");
    assert!(bindings.iter().any(|b| b.action == "pane.split.right" && b.keys == ["ctrl+shift+d"]));
    assert!(bindings.iter().any(|b| b.action == "client.sidebar.toggle" && b.keys == ["ctrl+b", "v"]));
    let desktop = request.resolved(&bindings);
    assert!(desktop.removed.contains(&"app.toggle_sidebar"));
    assert!(desktop.removed.contains(&"terminal.copy"));
    assert!(!desktop.removed.contains(&"pane.split_right"));

    profile.shortcuts.insert("rex.sidebar".into(), vec!["Ctrl+F8".into()]);
    let request = Request::with_workspace(&profile, 8, Some(&rows));
    let bindings = resolved(&request, "");
    let sidebar: Vec<_> = bindings.iter().filter(|b| b.action == "client.sidebar.toggle").collect();
    assert_eq!(sidebar.len(), 1);
    assert_eq!(sidebar[0].keys, ["ctrl+f8"]);
    assert!(!request.resolved(&bindings).removed.contains(&"app.toggle_sidebar"));
    profile.shortcuts.insert("rex.sidebar".into(), Vec::new());
    let request = Request::with_workspace(&profile, 9, Some(&rows));
    assert!(!resolved(&request, "").iter().any(|b| b.action == "client.sidebar.toggle"));
}

#[test]
fn an_otalk_sequence_keeps_its_mode_and_typed_tab_argument() {
    use super::super::KeyMatch;
    let mut go = declared("client.tab.goto", "v>enter", "");
    go.args = r#"{"index":-1}"#.into();
    go.mode = "studio".into();
    let enter = WorkspaceKey { args: r#"{"name":"studio","once":true}"#.into(), ..declared("client.mode.enter", "ctrl+b", "") };
    let rows = WorkspaceKeys::parse(vec![enter, go]).unwrap();
    let request = Request::with_workspace(&KeyboardProfile::default(), olo_kit_base::keys::generation(), Some(&rows));
    let bindings = resolved(&request, "");
    let mut engine = KeymapEngine::new(&bindings, &[], &[]);
    engine.use_desktop(&request.resolved(&bindings));
    let key = |text| olo_kit::Keystroke::parse(text).unwrap();
    assert!(matches!(engine.handle_key(&key("v"), false), KeyMatch::Passthrough));
    let KeyMatch::Execute { action, args: Some(args), .. } = engine.handle_key(&key("ctrl-b"), false) else { panic!("The app's mode key was not bound.") };
    assert_eq!(action, "client.mode.enter");
    engine.enter_mode(args["name"].as_str().unwrap().into(), args["once"].as_bool().unwrap());
    assert!(matches!(engine.handle_key(&key("v"), false), KeyMatch::Pending));
    assert_eq!(engine.pending_hints().unwrap().1[0].next_key, "↩");
    assert!(matches!(engine.handle_key(&key("enter"), false), KeyMatch::Execute { action, args, .. } if action == "client.tab.goto" && args == Some(json!({"index":-1}))));
    assert_eq!(engine.active_mode_name(), None);
}

#[test]
fn invalid_workspace_keys_fail_before_replacing_the_previous_map() {
    let row = declared("pane.split.right", "cmd+d", "rex.split-right");
    let mut accepted = None;
    assert!(WorkspaceKeys::replace(&mut accepted, vec![row.clone()]).unwrap());
    let first = accepted.clone().unwrap();
    assert!(!WorkspaceKeys::replace(&mut accepted, vec![row.clone()]).unwrap());
    for bad in [
        declared("pane.split.right", "ctrl+b>", ""),
        declared("pane.split.right", "cmd+d", "rex.close-pane"),
        declared("client.tab.previous", "ctrl+tab", "next-tab"),
        declared("unknown.client", "v", ""),
        WorkspaceKey { args: r#"{"index":0}"#.into(), ..declared("client.tab.goto", "v", "") },
        WorkspaceKey { args: r#"{"index":3}"#.into(), ..declared("client.tab.goto", "cmd+2", "rex.tab-2") },
        row.clone(),
    ] {
        assert!(WorkspaceKeys::replace(&mut accepted, vec![row.clone(), bad]).is_err());
        assert!(std::sync::Arc::ptr_eq(&first, accepted.as_ref().unwrap()));
    }
    assert!(WorkspaceKeys::replace(&mut accepted, Vec::new()).unwrap());
    assert!(!std::sync::Arc::ptr_eq(&first, accepted.as_ref().unwrap()));
}

#[test]
fn keyboard_can_replace_or_disable_a_workspace_tab_sequence() {
    let rows = WorkspaceKeys::parse(vec![declared("client.tab.next", "ctrl+b>t", "next-tab")]).unwrap();
    let mut profile = KeyboardProfile::default();
    let request = Request::with_workspace(&profile, 1, Some(&rows));
    let bindings = resolved(&request, "");
    assert!(bindings.iter().any(|b| b.keys == ["ctrl+b", "t"]));
    assert!(request.resolved(&bindings).removed_tabs[0]);

    profile.shortcuts.insert("next-tab".into(), vec!["Ctrl+F8".into()]);
    let request = Request::with_workspace(&profile, 2, Some(&rows));
    let bindings = resolved(&request, "");
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].keys, ["ctrl+tab"]);
    assert!(!request.resolved(&bindings).removed_tabs[0]);
    assert!(request.resolved(&[]).removed_tabs[0]);

    profile.shortcuts.insert("next-tab".into(), Vec::new());
    let request = Request::with_workspace(&profile, 3, Some(&rows));
    assert!(resolved(&request, "").is_empty());
    assert!(request.resolved(&[]).removed_tabs[0]);
}
