use super::*;

fn binding(keys: &[&str], action: &str) -> KeymapBinding {
    KeymapBinding { keys: keys.iter().map(|k| (*k).into()).collect(), action: action.into(), ..Default::default() }
}

fn press(engine: &mut KeymapEngine, key: &str) -> KeyMatch {
    engine.handle_key(&Keystroke::parse(key).unwrap(), false)
}

#[test]
fn the_first_available_binding_wins_even_when_it_starts_a_sequence() {
    let bindings = [binding(&["ctrl+k"], "session.new"), binding(&["ctrl+k"], "window.new"), binding(&["ctrl+b", "c"], "window.new"), binding(&["ctrl+b"], "session.new")];
    let mut engine = KeymapEngine::new(&bindings, &[], &[]);
    assert!(matches!(press(&mut engine, "ctrl-k"), KeyMatch::Execute { action, .. } if action == "session.new"));
    assert!(matches!(press(&mut engine, "ctrl-b"), KeyMatch::Pending));
    assert!(matches!(press(&mut engine, "c"), KeyMatch::Execute { action, .. } if action == "window.new"));
    engine.rebuild(&[bindings[3].clone(), bindings[2].clone()], &[], &[]);
    assert!(matches!(press(&mut engine, "ctrl-b"), KeyMatch::Execute { action, .. } if action == "session.new"));
}

#[test]
fn a_one_shot_mode_survives_fallback_and_a_blocked_key() {
    let mode = KeymapMode { name: "resize".into(), blocked: Some(vec![vec!["ctrl+x".into()]]), ..Default::default() };
    let mut own = binding(&["right"], "pane.focus_right");
    own.mode = Some(mode.name.clone());
    let mut engine = KeymapEngine::new(&[own, binding(&["ctrl+x"], "window.close"), binding(&["ctrl+k"], "window.new")], &[mode], &[]);
    engine.enter_mode("resize".into(), true);
    assert!(matches!(press(&mut engine, "ctrl-x"), KeyMatch::Blocked));
    assert!(matches!(press(&mut engine, "ctrl-k"), KeyMatch::Execute { action, .. } if action == "window.new"));
    assert_eq!(engine.active_mode_name(), Some("resize"));
    assert!(matches!(press(&mut engine, "right"), KeyMatch::Execute { action, .. } if action == "pane.focus_right"));
    assert_eq!(engine.active_mode_name(), None);
}

#[test]
fn escape_cancels_the_prefix_then_uses_the_explicit_mode_binding() {
    let mode = KeymapMode { name: "layout".into(), exclusive: true, ..Default::default() };
    let mut escape = binding(&["esc"], "app.toggle_sidebar");
    let mut sequence = binding(&["a", "b"], "window.new");
    escape.mode = Some(mode.name.clone());
    sequence.mode = Some(mode.name.clone());
    let mut engine = KeymapEngine::new(&[sequence, escape, binding(&["c"], "window.close")], &[mode], &[]);
    engine.enter_mode("outer".into(), false);
    engine.enter_mode("layout".into(), true);
    assert!(matches!(press(&mut engine, "c"), KeyMatch::Blocked));
    assert!(matches!(press(&mut engine, "a"), KeyMatch::Pending));
    assert!(matches!(press(&mut engine, "escape"), KeyMatch::Blocked));
    assert!(engine.pending_hints().is_none());
    assert_eq!(engine.active_mode_name(), Some("layout"));
    assert!(matches!(press(&mut engine, "escape"), KeyMatch::Execute { action, .. } if action == "app.toggle_sidebar"));
    assert_eq!(engine.active_mode_name(), Some("outer"));
    assert!(matches!(press(&mut engine, "escape"), KeyMatch::Blocked));
    assert_eq!(engine.active_mode_name(), None);
}

#[test]
fn mode_and_split_arguments_are_checked_before_dispatch() {
    for (id, args) in [
        ("client.mode.enter", json!({"name":"resize","mode":"other"})),
        ("client.mode.enter", json!({"name":" "})),
        ("client.mode.enter", json!({"name":"layout","once":"false"})),
        ("pane.split", json!({"direction":"diagonal"})),
        ("pane.split", json!({"direction":"right","extra":false})),
        ("pane.split_down", json!({"direction":"up"})),
        ("pane.resize", json!({"direction":"up","amount":0})),
        ("client.tab.goto", json!({"index":0})),
        ("client.tab.goto", json!({"index":1.5})),
        ("session.select", json!({"session_id":"s","window_id":null})),
        ("client.tab.new", json!(["unexpected"])),
    ] {
        assert!(decode_action(id, Some(args.clone())).is_err(), "{id} accepted {args}");
    }
    let legacy = decode_action("client.mode.enter", Some(json!({"mode":"layout","once":true}))).unwrap();
    assert_eq!(legacy.args, Some(json!({"name":"layout","once":true})));
    for id in ["pane.split_right", "pane.split.right"] {
        let split = decode_action(id, None).unwrap();
        assert_eq!(split.provider, "pane.split");
        assert_eq!(split.args, Some(json!({"direction":"right"})));
    }
    let last = decode_action("client.tab.goto", Some(json!({"index":-1}))).unwrap();
    assert_eq!(last.args, Some(json!({"index":-1})));
    assert_eq!(decode_action("client.tab.new", None).unwrap().provider, "window.new");
    assert_eq!(decode_action("window.new", None).unwrap().id, "client.tab.new");
}

fn event(key: &str) -> KeyDownEvent {
    KeyDownEvent { keystroke: Keystroke::parse(key).unwrap(), is_held: false }
}

#[test]
fn a_declined_or_invalid_binding_preserves_the_order_and_arguments_of_fallbacks() {
    let mut first = binding(&["ctrl+k"], "client.tab.goto");
    first.args = Some(json!({"index":4}));
    first.source = Some("init.lua".into());
    let mut invalid = first.clone();
    invalid.args = Some(json!({"index":0}));
    let mut fallback = first.clone();
    fallback.args = Some(json!({"index":2}));
    let mut engine = KeymapEngine::new(&[invalid, first, fallback, binding(&["ctrl+k"], "window.new")], &[], &[]);
    let mut requested = Vec::new();
    let chosen = engine.handle_event(&event("ctrl-k"), false, None, Some("terminal"), |_, args| {
        let index = args.unwrap()["index"].as_i64().unwrap();
        requested.push(index);
        index <= 2
    });
    assert_eq!(requested, [4, 2]);
    assert!(matches!(chosen, KeyMatch::Execute { action, args, target: KeyTarget::Client, .. } if action == "client.tab.goto" && args == Some(json!({"index":2}))));
    assert!(engine.diagnostics.iter().any(|d| d.source.as_deref() == Some("init.lua") && d.key.as_deref() == Some("ctrl+k")));
}

#[test]
fn a_mode_blocks_only_the_removed_sequence_and_leaves_other_prefix_hints() {
    let mode = KeymapMode { name: "layout".into(), blocked: Some(vec![vec!["ctrl+b".into(), "x".into()]]), ..Default::default() };
    let mut engine = KeymapEngine::new(&[binding(&["ctrl+b", "x"], "window.close"), binding(&["ctrl+b", "c"], "window.new")], &[mode], &[]);
    engine.enter_mode("layout".into(), true);
    assert!(matches!(press(&mut engine, "ctrl-b"), KeyMatch::Pending));
    let (_, hints) = engine.pending_hints().unwrap();
    assert_eq!(hints.iter().map(|h| h.label.as_str()).collect::<Vec<_>>(), ["New Tab"]);
    assert!(matches!(press(&mut engine, "x"), KeyMatch::Blocked));
    assert!(matches!(press(&mut engine, "ctrl-b"), KeyMatch::Pending));
    assert!(matches!(press(&mut engine, "c"), KeyMatch::Execute { action, .. } if action == "window.new"));
    assert_eq!(engine.active_mode_name(), Some("layout"));
}

#[test]
fn a_forwarded_physical_sequence_keeps_the_wire_spelling_and_dies_with_its_focus() {
    let mut engine = KeymapEngine::new(&[binding(&["ctrl+[Digit1]", "shift+g"], "client.key.forward")], &[], &[]);
    let first = event("ctrl-a");
    let last = event("shift-g");
    let start = |engine: &mut KeymapEngine, physical| engine.handle_event(&first, false, Some(physical), Some("terminal"), |_, _| true);
    assert!(matches!(start(&mut engine, 30), KeyMatch::Passthrough));
    assert!(matches!(start(&mut engine, 2), KeyMatch::Pending));
    assert!(engine.release(&first.keystroke, Some(2)));
    engine.clear_pending();
    assert!(matches!(press(&mut engine, "shift-g"), KeyMatch::Passthrough));
    assert!(matches!(start(&mut engine, 2), KeyMatch::Pending));
    let sent = engine.handle_event(&last, false, Some(34), Some("terminal"), |_, _| true);
    assert!(matches!(sent, KeyMatch::Execute { target: KeyTarget::Forward, prefix, .. } if prefix == ["ctrl+[Digit1]"]));
    assert!(!engine.release(&last.keystroke, Some(34)));
}

#[test]
fn a_repeat_cannot_choose_a_different_command_or_escape_into_the_next_pane() {
    let mut engine = KeymapEngine::new(&[binding(&["ctrl+d"], "window.new"), binding(&["ctrl+d"], "client.scroll.page_down")], &[], &[]);
    let mut e = event("ctrl-d");
    let down = engine.handle_event(&e, false, Some(32), Some("terminal"), |_, _| true);
    assert!(matches!(down, KeyMatch::Execute { action, .. } if action == "window.new"));
    e.is_held = true;
    assert!(matches!(engine.handle_event(&e, false, Some(32), Some("terminal"), |id, _| id != "window.new"), KeyMatch::Blocked));
    assert!(engine.release(&e.keystroke, Some(32)));
    e.is_held = false;
    let down = engine.handle_event(&e, false, Some(32), Some("terminal"), |id, _| id != "window.new");
    assert!(matches!(down, KeyMatch::Execute { action, .. } if action == "client.scroll.page_down"));
    e.is_held = true;
    let repeat = engine.handle_event(&e, false, Some(32), Some("terminal"), |_, _| true);
    assert!(matches!(repeat, KeyMatch::Execute { action, .. } if action == "client.scroll.page_down"));
    engine.clear_pending();
    assert!(matches!(engine.handle_event(&e, false, Some(32), Some("terminal"), |_, _| true), KeyMatch::Blocked));
    assert!(engine.release(&e.keystroke, Some(32)));
    assert!(!engine.release(&e.keystroke, Some(32)));
}

#[path = "../../../../crates/rex/tests/scratch/mod.rs"]
mod scratch;

#[tokio::test]
#[ignore = "needs the verified preview and snapshot builds in OLO_REX_TEST_BUILDS"]
async fn pinned_keymaps_resolve_browser_keys_and_palette_visibility() -> scratch::Result {
    use olo_rex_client::{ApiRange, KeymapLayer};

    let root = std::path::PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, revision) in [("1.1.0-preview.4", 69), ("1.1.0-snapshot.3927", 75), ("1.1.0-snapshot.3930", 75)] {
        let server = scratch::Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("No private server")?;
        let (ctrl, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
        assert_eq!(ctrl.server_version().await?.payload.version, version);
        let layers = [KeymapLayer { name: "Fixture".into(), bindings: vec![binding(&["j"], "window.new")], ..Default::default() }];
        let defaults = [KeymapAction { name: "window.new".into(), title: Some("New Window".into()), kind: Some("client".into()), ..Default::default() }];
        // Action keys describe the block's defaults. The binding list
        // determines whether the client should consume a matching key.
        let resolved = ctrl.client_keymap(&defaults, &[], &[]).await?.payload;
        let actions = resolved.actions.as_deref().ok_or("No server actions")?;
        let mut engine = KeymapEngine::default();
        engine.rebuild_with_actions(&resolved.bindings, resolved.modes.as_deref().unwrap_or_default(), &resolved.diagnostics, actions);
        let next = "com.superlogical.fs.select_next";
        let key = actions.iter().find(|a| a.name == next).ok_or("Missing browser action")?;
        assert!(key.keys.iter().any(|key| key.key == "j"));
        assert_eq!(key.no_palette, revision == 75);
        assert_eq!(engine.target(next), Some(KeyTarget::Block));
        if revision == 75 {
            assert!(engine.server_actions().any(|a| a.name == "com.superlogical.fs.go_parent"));
            assert!(!engine.server_actions().any(|a| a.name == next));
            assert!(engine.server_actions().all(|a| !a.no_palette));
        }
        let select = |engine: &mut KeymapEngine, creator| engine.handle_event(&event("j"), false, None, Some(creator), |_, _| true);
        assert!(matches!(select(&mut engine, "com.superlogical.fs"), KeyMatch::Passthrough));
        assert!(matches!(select(&mut engine, "com.superlogical.viewer"), KeyMatch::Passthrough));

        // The browser and viewer both advertise j. An explicit client
        // assignment must not gain an extra scope from those display keys.
        let bound = ctrl.client_keymap(&defaults, &[], &layers).await?.payload;
        let assigned = bound.bindings.iter().find(|b| b.keys == ["j"]).ok_or("Missing explicit key assignment")?;
        assert!(assigned.block_type.is_none() && assigned.action == "window.new");
        engine.rebuild_with_actions(&bound.bindings, bound.modes.as_deref().unwrap_or_default(), &bound.diagnostics, bound.actions.as_deref().unwrap_or_default());
        for creator in ["com.superlogical.fs", "com.superlogical.viewer", "com.superlogical.terminal"] {
            assert!(matches!(select(&mut engine, creator), KeyMatch::Execute { target: KeyTarget::Client, action, .. } if action == "window.new"));
        }
        ctrl.close();
        eprintln!("PASS {version} browser key precedence and application palette at {revision}");
    }
    Ok(())
}

#[test]
fn only_the_matching_block_gets_a_scoped_key_and_hidden_methods_stay_out_of_the_palette() {
    let mut engine = KeymapEngine::default();
    let block = KeymapAction { name: "com.superlogical.fs.open_entry".into(), kind: Some("block".into()), no_palette: true, title: Some("Open".into()), ..Default::default() };
    let script = KeymapAction { name: "dev_layout".into(), kind: Some("lua".into()), title: Some("Development Layout".into()), ..Default::default() };
    let mut scoped = binding(&["enter"], &block.name);
    scoped.block_type = Some("com.superlogical.fs".into());
    engine.rebuild_with_actions(&[scoped, binding(&["enter"], "dev_layout"), binding(&["p"], &block.name)], &[], &[], &[block, script]);
    let key = |engine: &mut KeymapEngine, block_type| engine.handle_event(&event("enter"), false, None, Some(block_type), |_, _| true);
    assert!(matches!(key(&mut engine, "com.superlogical.fs"), KeyMatch::Execute { target: KeyTarget::Forward, .. }));
    assert!(matches!(key(&mut engine, "com.superlogical.terminal"), KeyMatch::Execute { target: KeyTarget::Server, .. }));
    assert!(matches!(engine.handle_event(&event("p"), false, None, Some("com.superlogical.fs"), |_, _| true), KeyMatch::Execute { target: KeyTarget::Block, .. }));
    assert_eq!(engine.server_actions().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["dev_layout"]);
}

#[test]
fn lua_and_send_key_keep_position_layout_shift_and_phase_separate() {
    let mut key = event("shift-a");
    key.keystroke.key_char = Some("A".into());
    let press = to_forwarded_key(&key, false, Some(16));
    assert_eq!((press.key.as_str(), press.mods.as_str(), press.consumed_mods.as_str(), press.text.as_str(), press.unshifted_codepoint), ("key_q", "shift", "shift", "A", 97));
    key.is_held = true;
    assert_eq!(to_forwarded_key(&key, false, Some(16)).action, "repeat");
    assert_eq!(released_key(&key.keystroke, false, Some(16)).action, "release");
    let command = event("ctrl-shift-a");
    assert_eq!(to_forwarded_key(&command, true, Some(30)).mods, "super");
    assert_eq!(to_rex_key_event(&command, true).mods, "ctrl");
    assert_eq!(parse_send_key("alt+left").unwrap().key, "arrow_left");
    assert_eq!(parse_send_key("cmd+[Digit1]").unwrap().key, "digit_1");
    assert!(decode_action("pane.send_key", Some(json!({"key":"ctrl+b>c"}))).is_err());
}

#[test]
fn the_advertisement_keeps_the_old_ids_and_scopes_bridge_metadata_by_revision() {
    for revision in [19, 31, 69, 75] {
        let actions = register_actions_for(revision);
        let mut names = std::collections::HashSet::new();
        assert!(actions.iter().all(|a| names.insert(a.name.as_str())));
        for id in ["pane.split_right", "pane.split.right", "client.tab.goto", "window.select_9", "app.toggle_sidebar", "client.sidebar.toggle", "olo.open"] {
            assert!(names.contains(id), "revision {revision} omitted {id}");
        }
        assert!(action_spec("olo.open").is_none());
        assert_eq!(action_spec("olo.passwords.fill").unwrap().permission, Permission::LocalOnly);
        let bridge = actions.iter().find(|a| a.name == "olo.open").unwrap();
        let wire = serde_json::to_value(bridge).unwrap();
        assert_eq!(wire.get("no_palette"), (revision >= 75).then_some(&Value::Bool(true)));
        let mode = actions.iter().find(|a| a.name == "client.mode.enter").unwrap().args.as_ref().unwrap();
        assert_eq!(mode["properties"]["name"]["type"], "string");
        assert_eq!(mode["properties"]["mode"]["type"], "string");
    }
}

#[test]
fn a_reload_retires_an_unavailable_mode_and_its_partial_sequence() {
    let enter = KeymapBinding { args: Some(json!({"mode":"layout"})), ..binding(&["ctrl+k"], "client.mode.enter") };
    let fallback = binding(&["ctrl+k"], "app.toggle_sidebar");
    let sequence = binding(&["layout/ctrl+b>c"], "window.new");
    let mut engine = KeymapEngine::new(&[enter.clone(), fallback.clone(), sequence], &[], &[]);
    assert!(matches!(press(&mut engine, "ctrl-k"), KeyMatch::Execute { action, .. } if action == "client.mode.enter"));
    engine.enter_mode("layout".into(), false);
    assert!(matches!(press(&mut engine, "ctrl-b"), KeyMatch::Pending));
    engine.rebuild(&[enter, fallback], &[], &[]);
    assert!(!engine.engaged());
    assert!(matches!(press(&mut engine, "c"), KeyMatch::Passthrough));
    assert!(matches!(press(&mut engine, "ctrl-k"), KeyMatch::Execute { action, .. } if action == "app.toggle_sidebar"));
}

#[test]
fn showing_hints_does_not_finish_the_sequence_and_composition_cancels_it() {
    let mut engine = KeymapEngine::new(&[binding(&["ctrl+b", "c"], "window.new"), binding(&["f1"], "client.key_hints.show")], &[], &[]);
    assert!(matches!(press(&mut engine, "ctrl-b"), KeyMatch::Pending));
    assert!(matches!(press(&mut engine, "f1"), KeyMatch::Execute { action, .. } if action == "client.key_hints.show"));
    assert!(engine.pending());
    assert!(matches!(press(&mut engine, "c"), KeyMatch::Execute { action, .. } if action == "window.new"));
    assert!(matches!(press(&mut engine, "ctrl-b"), KeyMatch::Pending));
    let mut composing = event("c");
    composing.keystroke.composing = true;
    assert!(matches!(engine.handle_event(&composing, false, None, Some("terminal"), |_, _| true), KeyMatch::Passthrough));
    assert!(!engine.pending());
    assert!(matches!(press(&mut engine, "c"), KeyMatch::Passthrough));
}

#[test]
fn alt_composition_reaches_the_terminal_after_shortcuts_and_leaves_named_keys_alone() {
    use olo_kit::{Cx, Element, View, WindowOptions, div, lint};

    struct Terminal;
    impl View for Terminal {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div()
        }
    }

    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Input", 240., 80.), |_| Terminal);
    let (plain, text, arrow, shortcut) = lint::drawn(&window, |cx| {
        let mut e = event("alt-e");
        e.keystroke.key_char = Some("é".into());
        let plain = to_rex_key_event(terminal_key(&e, cx).as_ref(), false);
        cx.set_alt_composition(true, true);
        let text = to_rex_key_event(terminal_key(&e, cx).as_ref(), false);
        let arrow = to_rex_key_event(terminal_key(&event("alt-left"), cx).as_ref(), false);
        let mut engine = KeymapEngine::new(&[binding(&["alt+e"], "window.new")], &[], &[]);
        let shortcut = engine.handle_event(&e, false, None, Some("terminal"), |_, _| true);
        (plain, text, arrow, shortcut)
    });
    window.close();
    assert_eq!(plain.mods, "alt");
    assert_eq!((text.text.as_str(), text.mods.as_str()), ("é", ""));
    assert_eq!((arrow.key.as_str(), arrow.mods.as_str()), ("arrow_left", "alt"));
    assert!(matches!(shortcut, KeyMatch::Execute { action, .. } if action == "window.new"));
}

#[test]
fn picker_keys_never_start_a_terminal_command_or_take_text_and_composition() {
    let bindings = [
        binding(&["ctrl+j"], "window.close"),
        binding(&["ctrl+j", "s"], "window.new"),
        binding(&["ctrl+j"], "client.list.next"),
        binding(&["ctrl+j"], "client.list.previous"),
        binding(&["ctrl+k"], "client.list.previous"),
        binding(&["ctrl+b", "k"], "client.list.previous"),
        binding(&["ctrl+c"], "client.list.next"),
        binding(&["a"], "client.list.next"),
        binding(&["k"], "client.list.next"),
        binding(&["shift+l"], "client.list.next"),
        binding(&["ctrl+alt+k"], "client.list.next"),
    ];
    let mut map = KeymapEngine::new(&bindings, &[], &[]);
    assert_eq!(map.picker_step(&event("ctrl-j"), false, None), Some(true));
    assert_eq!(map.picker_step(&event("ctrl-k"), false, None), Some(false));
    for key in ["a", "k", "shift-l", "ctrl-b", "ctrl-c"] {
        assert_eq!(map.picker_step(&event(key), false, None), None);
    }
    let mut compose = event("ctrl-k");
    compose.keystroke.composing = true;
    assert_eq!(map.picker_step(&compose, false, None), None);
    let mut typing = event("ctrl-alt-k");
    typing.keystroke.key_char = Some("ķ".into());
    assert_eq!(map.picker_step(&typing, false, None), None);
    assert!(!map.engaged());
    let mode = KeymapMode { name: "picker".into(), blocked: Some(vec![vec!["ctrl+j".into()]]), ..Default::default() };
    map.rebuild(&bindings, &[mode], &[]);
    map.enter_mode("picker".into(), true);
    assert_eq!(map.picker_step(&event("ctrl-j"), false, None), None);
    assert_eq!(map.picker_step(&event("ctrl-k"), false, None), Some(false));
    assert_eq!(map.active_mode_name(), Some("picker"));
}

#[test]
fn explicit_mode_exit_clears_the_prefix_and_leaves_only_the_intended_stack() {
    let mut map = KeymapEngine::new(&[binding(&["ctrl+b", "c"], "window.new")], &[], &[]);
    map.enter_mode("outer".into(), false);
    map.enter_mode("inner".into(), false);
    assert!(matches!(press(&mut map, "ctrl-b"), KeyMatch::Pending));
    map.exit_mode();
    assert_eq!(map.active_mode_name(), Some("outer"));
    assert!(matches!(press(&mut map, "c"), KeyMatch::Passthrough));
    map.enter_mode("inner".into(), false);
    assert!(matches!(press(&mut map, "ctrl-b"), KeyMatch::Pending));
    map.exit_all_modes();
    assert!(!map.engaged());
    assert!(matches!(press(&mut map, "c"), KeyMatch::Passthrough));
}

#[test]
fn shortcut_setting_arguments_agree_with_the_preferences_provider() {
    let size = "client.setting.terminal.typography.size";
    assert!(command::check_setting(size, &json!({"increase":u64::MAX})).is_ok());
    assert!(command::check_setting(size, &json!({"increase":1.5})).is_err());
    assert!(command::check_setting("client.setting.interface.tabs.count", &json!({"value":2.5})).is_err());
    assert!(command::check_setting("client.setting.terminal.keyboard.sequence_hints", &json!({"value":null})).is_err());
}

#[test]
fn registration_and_report_follow_the_selected_revision_for_all_names() {
    for revision in [19, 20, 21, 22, 30, 31, 69, 75] {
        let report = command_report(revision);
        let registered = report["registration"].as_array().unwrap();
        for (id, minimum) in [
            ("session.undo_close", 20),
            ("client.tab.move_to_next_session", 22),
            ("client.tab.move_to_previous_session", 22),
            ("pane.move_to_new_tab", 31),
            ("client.tab.new", 0),
            ("client.sidebar.toggle", 0),
        ] {
            let spec = action_spec(id).unwrap();
            let row = report["commands"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap();
            let expected = spec.supported && revision >= minimum;
            assert_eq!(row["minimum_revision"], minimum);
            assert_eq!(row["supported"], expected);
            for name in std::iter::once(id).chain(spec.aliases.iter().copied()) {
                assert_eq!(registered.iter().any(|r| r["name"] == name), expected, "{name} on {revision}");
            }
        }
    }
}

#[test]
fn hosted_hints_keep_the_letter_lowercase_and_the_shift_marker_visible() {
    for (key, native, hosted) in [("ctrl+b", "⌃B", "⌃b"), ("v", "V", "v"), ("shift+v", "⇧V", "⇧v"), ("enter", "↩", "↩")] {
        let chord = KeyChord::parse(key).unwrap();
        assert_eq!(chord.hint(false), native);
        assert_eq!(chord.hint(true), hosted);
    }
}

#[test]
fn search_steps_honor_configuration_modes_and_composition() {
    let mut map = KeymapEngine::default();
    assert_eq!(map.search_step(&event("ctrl-j"), false, None), Some(true));
    assert_eq!(map.search_step(&event("ctrl-k"), false, None), Some(false));
    for key in ["j", "k", "ctrl-alt-j", "ctrl-shift-k"] {
        assert_eq!(map.search_step(&event(key), false, None), None);
    }
    let mut composing = event("ctrl-j");
    composing.keystroke.composing = true;
    assert_eq!(map.search_step(&composing, false, None), None);
    map.enter_mode("resize".into(), false);
    assert_eq!(map.search_step(&event("ctrl-j"), false, None), None);
    map.exit_all_modes();
    map.rebuild(&[binding(&["ctrl+j"], "client.list.previous")], &[], &[]);
    assert_eq!(map.search_step(&event("ctrl-j"), false, None), Some(false));
}

#[test]
fn escape_leaves_the_top_mode_before_checking_outer_or_global_shortcuts() {
    let mut map = KeymapEngine::new(&[binding(&["esc"], "window.close"), binding(&["outer/esc"], "app.toggle_sidebar"), binding(&["inner/g>g"], "window.new")], &[], &[]);
    map.enter_mode("outer".into(), false);
    map.enter_mode("inner".into(), false);
    assert!(matches!(press(&mut map, "g"), KeyMatch::Pending));
    assert!(matches!(press(&mut map, "escape"), KeyMatch::Blocked));
    assert_eq!(map.active_mode_name(), Some("inner"));
    assert!(matches!(press(&mut map, "escape"), KeyMatch::Blocked));
    assert_eq!(map.active_mode_name(), Some("outer"));
    assert!(matches!(press(&mut map, "escape"), KeyMatch::Execute { action, .. } if action == "app.toggle_sidebar"));
    map.exit_mode();
    map.enter_mode("inner".into(), false);
    assert!(matches!(press(&mut map, "escape"), KeyMatch::Blocked));
    assert!(matches!(press(&mut map, "escape"), KeyMatch::Execute { action, .. } if action == "window.close"));
}

#[test]
fn a_nested_mode_tries_outer_bindings_and_consumes_only_their_own_once_flag() {
    let mut map = KeymapEngine::new(
        &[
            binding(&["g"], "window.close"),
            binding(&["outer/g>g"], "window.new"),
            binding(&["inner/v"], "app.toggle_sidebar"),
            binding(&["outer/ctrl+j"], "client.list.previous"),
            binding(&["ctrl+j"], "client.list.next"),
        ],
        &[],
        &[],
    );
    map.enter_mode("outer".into(), true);
    map.enter_mode("inner".into(), true);
    assert_eq!(map.picker_step(&event("ctrl-j"), false, None), Some(false));
    assert!(matches!(press(&mut map, "g"), KeyMatch::Pending));
    assert!(matches!(press(&mut map, "g"), KeyMatch::Execute { action, .. } if action == "window.new"));
    assert_eq!(map.active_mode_name(), Some("inner"));
    assert!(matches!(press(&mut map, "v"), KeyMatch::Execute { action, .. } if action == "app.toggle_sidebar"));
    assert_eq!(map.active_mode_name(), None);
    assert!(matches!(press(&mut map, "g"), KeyMatch::Execute { action, .. } if action == "window.close"));
}

#[test]
fn nested_modes_respect_blocks_and_exclusive_boundaries() {
    let outer = KeymapMode { name: "outer".into(), exclusive: true, ..Default::default() };
    let inner = KeymapMode { name: "inner".into(), blocked: Some(vec![vec!["g".into(), "a".into()], vec!["ctrl+k".into()]]), ..Default::default() };
    let mut map = KeymapEngine::new(
        &[
            binding(&["outer/g>a"], "window.close"),
            binding(&["outer/g>b"], "window.new"),
            binding(&["outer/ctrl+k"], "client.list.previous"),
            binding(&["ctrl+j"], "client.list.next"),
            binding(&["v"], "app.toggle_sidebar"),
        ],
        &[outer, inner],
        &[],
    );
    map.enter_mode("outer".into(), false);
    map.enter_mode("inner".into(), false);
    assert_eq!(map.picker_step(&event("ctrl-k"), false, None), None);
    assert_eq!(map.picker_step(&event("ctrl-j"), false, None), None);
    assert!(matches!(press(&mut map, "v"), KeyMatch::Blocked));
    assert!(matches!(press(&mut map, "z"), KeyMatch::Blocked));
    assert!(matches!(press(&mut map, "g"), KeyMatch::Pending));
    let (_, hints) = map.pending_hints().unwrap();
    assert_eq!(hints.iter().map(|h| h.label.as_str()).collect::<Vec<_>>(), ["New Tab"]);
    assert!(matches!(press(&mut map, "a"), KeyMatch::Blocked));
    assert!(matches!(press(&mut map, "g"), KeyMatch::Pending));
    assert!(matches!(press(&mut map, "b"), KeyMatch::Execute { action, .. } if action == "window.new"));
}

#[test]
fn application_keys_ignore_letter_case_and_require_an_explicit_shift() {
    for (typed, resolved) in [("Ctrl+B", "ctrl+b"), ("ctrl+shift+C", "ctrl+shift+c"), ("Win+F", "cmd+f"), ("Cmd+Shift+D", "shift+cmd+d")] {
        assert_eq!(KeyChord::parse(typed).unwrap(), KeyChord::parse(resolved).unwrap());
    }
    assert_eq!(parse_send_key("CTRL+B").unwrap().mods, "ctrl");
    assert_eq!(parse_send_key("B").unwrap().text, "b");
    assert_eq!(parse_send_key("shift+B").unwrap().text, "B");
    let mut map = KeymapEngine::new(&[binding(&["Ctrl+B", "V"], "window.new")], &[], &[]);
    assert!(matches!(press(&mut map, "ctrl-shift-b"), KeyMatch::Passthrough));
    assert!(matches!(press(&mut map, "ctrl-b"), KeyMatch::Pending));
    assert!(matches!(press(&mut map, "v"), KeyMatch::Execute { action, .. } if action == "window.new"));
}

#[test]
fn viewer_bindings_keep_lowercase_and_uppercase_as_distinct_keys() {
    let viewer = |key: &str, action: &str| KeymapBinding { block_type: Some("com.superlogical.viewer".into()), ..binding(&[key], action) };
    let mut map = KeymapEngine::new(&[viewer("ctrl+D", "com.superlogical.viewer.upper"), viewer("ctrl+d", "com.superlogical.viewer.lower")], &[], &[]);
    for (key, expected) in [("ctrl-d", "com.superlogical.viewer.lower"), ("ctrl-shift-d", "com.superlogical.viewer.upper")] {
        let result = map.handle_event(&event(key), false, None, Some("com.superlogical.viewer"), |_, _| true);
        assert!(matches!(result, KeyMatch::Execute { target: KeyTarget::Forward, action, .. } if action == expected));
    }
}

#[test]
fn importing_a_theme_requires_the_local_absolute_path() {
    let spec = action_spec("client.theme.import").unwrap();
    let check = |path: &str| command::validate(spec, json!({"path":path}).as_object().unwrap());
    assert!(check("/tmp/Ocean Blue.itermcolors").is_ok());
    for path in ["Ocean Blue.itermcolors", "themes/blue", "~/blue", "file:///themes/blue"] {
        assert!(check(path).is_err(), "{path}");
    }
}

#[test]
fn copy_mode_prefers_its_configured_sequences_without_running_shell_bindings() {
    let mut map = KeymapEngine::new(
        &[
            binding(&["ctrl+b"], "client.key.forward"),
            binding(&["ctrl+b>y"], "pane.copy_mode.yank"),
            binding(&["v"], "window.close"),
            binding(&["v"], "pane.copy_mode.exit"),
            binding(&["h"], "pane.close"),
        ],
        &[],
        &[],
    );
    let copy = |map: &mut KeymapEngine, key| map.copy_key(&event(key), false, None);
    assert!(matches!(copy(&mut map, "ctrl-b"), KeyMatch::Pending));
    assert!(matches!(copy(&mut map, "escape"), KeyMatch::Blocked));
    assert!(matches!(copy(&mut map, "y"), KeyMatch::Passthrough));
    assert!(matches!(copy(&mut map, "ctrl-b"), KeyMatch::Pending));
    assert!(matches!(copy(&mut map, "y"), KeyMatch::Execute { action, .. } if action == "pane.copy_mode.yank"));
    assert!(matches!(copy(&mut map, "h"), KeyMatch::Passthrough));
    assert!(matches!(copy(&mut map, "v"), KeyMatch::Execute { action, .. } if action == "pane.copy_mode.exit"));
    let mut held = event("v");
    held.is_held = true;
    assert!(matches!(map.handle_event(&held, false, None, Some("terminal"), |_, _| true), KeyMatch::Blocked));
    assert!(map.release(&held.keystroke, None));
    assert!(matches!(press(&mut map, "v"), KeyMatch::Execute { action, .. } if action == "window.close"));
}

#[test]
fn one_bad_lua_binding_has_one_problem_and_keeps_its_fallback() {
    let mut unknown = binding(&["ctrl+f8"], "unknown.olo.fixture");
    unknown.source = Some("init.lua:1".into());
    let warning = KeymapDiagnostic {
        severity: "warning".into(),
        source: unknown.source.clone(),
        message: r#"unknown action "unknown.olo.fixture""#.into(),
        action: Some(unknown.action.clone()),
        key: Some("ctrl+f8".into()),
        mode: None,
    };
    let fallback = binding(&["ctrl+f8"], "window.new");
    let mut engine = KeymapEngine::new(&[unknown.clone(), fallback], &[], std::slice::from_ref(&warning));
    assert_eq!(engine.diagnostics.len(), 1);
    assert_eq!(engine.diagnostics[0].message, warning.message);
    assert!(matches!(press(&mut engine, "ctrl-f8"), KeyMatch::Execute { action, .. } if action == "window.new"));

    let mut other = unknown.clone();
    other.source = Some("init.lua:2".into());
    let mut scoped = unknown.clone();
    scoped.mode = Some("resize".into());
    let mut unrelated = warning.clone();
    unrelated.message = "A different warning on the same line".into();
    engine.rebuild(&[unknown.clone(), other, scoped], &[], &[warning]);
    assert_eq!(engine.diagnostics.len(), 3);
    assert_eq!(engine.diagnostics[1].source.as_deref(), Some("init.lua:2"));
    assert_eq!(engine.diagnostics[2].mode.as_deref(), Some("resize"));
    engine.rebuild(&[unknown], &[], &[unrelated]);
    assert_eq!(engine.diagnostics.len(), 2);
}

#[test]
fn every_hosted_workspace_name_decodes_the_registered_arguments() {
    // The process chooses its command catalog once, after loading the profile.
    let home = crate::test_dir::new("rex-decode-");
    let name = "keymap::tests::every_hosted_workspace_name_decodes_the_registered_arguments";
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
    let _client = crate::HostedRex::prepare(home.path()).unwrap();
    let revision = olo_rex_client::REX_API_REVISION;
    let mut wire = HashMap::new();
    for entry in register_actions_for(revision) {
        assert!(wire.insert(entry.name.clone(), entry.args).is_none(), "{} registered twice", entry.name);
    }
    // Bridge requests have a separate permission and argument path.
    for entry in bridge_catalog() {
        assert_eq!(wire.remove(entry.id), Some(entry.args_schema), "{} bridge schema", entry.id);
        assert!(action_spec(entry.id).is_none() && decode_action(entry.id, None).is_err(), "{} reached the workspace", entry.id);
    }
    let notice = crate::hub::client::INPUT_NOTICE;
    let schema = wire.remove(notice).unwrap().unwrap();
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(["question", "pid"]));
    assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
    assert!(action_spec(notice).is_none() && decode_action(notice, Some(json!({"question":"1","pid":2}))).is_err());
    for spec in action_catalog() {
        for id in std::iter::once(spec.id).chain(spec.aliases.iter().copied()) {
            if !spec.supports_revision(revision) {
                assert!(!wire.contains_key(id), "{id} is unavailable on API {revision}");
                assert!(decode_action(id, None).is_err(), "{id} decoded without a provider");
                continue;
            }
            let schema = wire.remove(id).unwrap_or_else(|| panic!("{id} missing from registration"));
            check_registered_arguments(id, spec, schema.as_ref());
        }
    }
    assert!(wire.is_empty(), "unaccounted registrations {:?}", wire.keys());
}

fn check_registered_arguments(id: &str, spec: &CommandSpec, schema: Option<&Value>) {
    let verify = |args: Option<Value>, expected: bool| {
        let decoded = decode_action(id, args.clone());
        assert_eq!(decoded.is_ok(), expected, "{id} {args:?} decoded as {decoded:?}");
        if let Ok(command) = decoded {
            assert_eq!((command.id, command.provider), (spec.id, spec.provider), "{id} {args:?}");
            if command.id.starts_with("pane.copy_mode.") {
                command.copy_command().unwrap_or_else(|e| panic!("{id} {args:?} failed copy mode conversion: {e}"));
            }
            if let Some(tab) = id.strip_prefix("window.select_") {
                assert_eq!(command.args, Some(json!({"index":tab.parse::<u32>().unwrap()})), "{id} selected the wrong tab");
            }
        }
    };
    for bad in [json!(false), json!([]), json!(0), json!("")] {
        verify(Some(bad), false);
    }
    let mut sample = json!({});
    let Some(schema) = schema else {
        verify(None, true);
        verify(Some(sample), true);
        verify(Some(json!({"unexpected":true})), false);
        return;
    };
    assert_eq!(schema["type"], "object", "{id}");
    assert_eq!(schema["additionalProperties"], false, "{id}");
    let properties = schema["properties"].as_object().unwrap_or_else(|| panic!("{id} must declare its argument names"));
    for (field, rule) in properties {
        sample[field] = if let Some(choices) = rule["enum"].as_array() {
            choices.first().unwrap_or_else(|| panic!("{id}.{field} has no choices")).clone()
        } else {
            match rule["type"].as_str() {
                Some("integer" | "number") => json!(1),
                Some("boolean") => json!(true),
                Some("string") if field == "value" => crate::settings::otalk::SETTINGS.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("{id}.{field} needs a sample")).default_value(),
                Some("string") if field == "path" => json!("/fixture/theme.json"),
                Some("string") if field == "url" => json!("file:///fixture/notes"),
                Some("string") if field == "key" => json!("a"),
                Some("string") => json!("layout"),
                _ => panic!("{id}.{field} needs an example for {rule}"),
            }
        };
    }
    verify(Some(sample.clone()), true);
    let required = schema["required"].as_array().map(Vec::as_slice).unwrap_or_default();
    let minimum = schema["minProperties"].as_u64().unwrap_or(0);
    let empty = required.is_empty() && minimum == 0 && schema.get("anyOf").is_none();
    verify(None, empty);
    verify(Some(json!({})), empty);
    if id == "client.mode.enter" {
        verify(Some(json!({"once":true})), false);
        verify(Some(json!({"mode":"a","name":"b"})), false);
    }
    for (field, rule) in properties {
        let mut missing = sample.clone();
        let args = missing.as_object_mut().unwrap();
        args.remove(field);
        let allowed = !required.contains(&json!(field)) && args.len() as u64 >= minimum;
        verify(Some(missing), allowed);
        let mut trial = sample.clone();
        for bad in [Value::Null, json!({"wrong":"type"})] {
            trial[field] = bad;
            verify(Some(trial.clone()), false);
        }
        if let Some(choices) = rule["enum"].as_array() {
            for choice in choices {
                trial[field] = choice.clone();
                verify(Some(trial.clone()), true);
            }
            trial[field] = json!("unknown.choice");
            verify(Some(trial), false);
        }
    }
    sample["unexpected"] = json!(true);
    verify(Some(sample), false);
}
