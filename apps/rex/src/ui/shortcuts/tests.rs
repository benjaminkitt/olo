use super::*;
use olo_kit::lint::drawn;
use olo_rex_client::KeymapBinding;

#[test]
fn configuration_requires_a_local_source_and_a_known_path() {
    use crate::hub::client::Call;
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::configuration_requires_a_local_source_and_a_known_path") else { return };
    let missing = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command("client.config.copy_path", None, cx)).unwrap());
    assert!(matches!(missing, ProviderRun::Ready(Err(e)) if e.code == "refused" && e.message == "No configuration path is available"));

    let (control, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests());
    let source = {
        let mut state = desk.hub.state.lock().unwrap();
        let mut host = crate::hub::HostRuntime::test_connected("work", HashMap::new());
        host.control = Some(control);
        state.host_order = vec!["local".into(), "work".into()];
        state.hosts.insert("work".into(), host);
        let mut policy = state.settings.policy_for_host("work", false);
        policy.allow_ui_remote_control = true;
        policy.allow_remote_control = true;
        state.settings.host_policies.insert("work".into(), policy);
        Source::capture(&state, "work").unwrap()
    };
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectHost("work".into()), cx)).unwrap();
    });
    drawn(&desk.window, move |cx| {
        cx.update_main_view(move |v: &mut RexWindow, cx| {
            assert_eq!(v.active_host, "work");
            let destination = v.current_destination().unwrap();
            for id in ["client.config.reload", "app.reload_config", "client.config.copy_path"] {
                let command = keymap::decode_action(id, None).unwrap();
                let call = Call::queued(source.clone(), Instant::now() + Duration::from_secs(5));
                let result = v.remote_provider(&destination, &call, &command, "remote", false, cx);
                assert!(matches!(result, ProviderRun::Ready(Err(e)) if e.code == "refused" && e.message == "Only the local Rex server can manage this configuration."));
            }
        })
        .unwrap();
    });
    assert!(requests.try_recv().is_err());
}

#[test]
fn a_configuration_reload_cannot_report_success_after_reconnection() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::a_configuration_reload_cannot_report_success_after_reconnection") else { return };
    let (first, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests());
    let (replacement, mut next) = desk.hub.rt.block_on(desk.hub.test_requests());
    desk.hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = Some(first);
    let result = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command("app.reload_config", None, cx)).unwrap());
    desk.hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (outcome, ()) = tokio::join!(result.finish(), async {
                let (request, reply) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "server.config_reload");
                desk.hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = Some(replacement);
                reply.send(json!({"generation":9,"diagnostics":[]})).unwrap();
            });
            let error = outcome.unwrap_err();
            assert_eq!(error.message, "The local Rex server changed during the reload.");
            assert!(next.try_recv().is_err());
        })
        .await
        .unwrap();
    });
}

#[test]
fn removing_a_default_in_rex_keeps_the_menu_item_and_restore_returns_its_key() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::removing_a_default_in_rex_keeps_the_menu_item_and_restore_returns_its_key") else { return };
    let profile = crate::test_dir::new("rex-defaults-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    desk.install_sidebar_menu();
    olo_kit_base::keys::use_command_profile("olo.rex");
    olo_kit_base::keys::set(&olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Windows));
    let (ctrl, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(31)));
    for removed in [false, true, false] {
        let (reply, desktop) = desk.hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (result, ()) = tokio::join!(keymap::negotiate(&ctrl, "local", &[], &[]), async {
                    let (request, respond) = requests.recv().await.unwrap();
                    assert_eq!(request["method"], "client.keymap");
                    let layer = &request["payload"]["defaults"][0];
                    assert_eq!(layer["name"], "olo-desktop");
                    let mut bindings: Vec<KeymapBinding> = serde_json::from_value(layer["bindings"].clone()).unwrap();
                    assert!(bindings.iter().any(|b| b.action == "client.sidebar.toggle" && b.keys == ["ctrl+shift+b"]));
                    if removed {
                        bindings.retain(|b| b.action != "client.sidebar.toggle");
                    }
                    for binding in &mut bindings {
                        binding.source = Some("olo-desktop".into());
                    }
                    respond.send(json!({"bindings":bindings, "config":{"path":"init.lua","exists":true}})).unwrap();
                });
                result.unwrap()
            })
            .await
            .unwrap()
        });
        let mut engine = KeymapEngine::new(&reply.bindings, &[], &[]);
        engine.use_desktop(&desktop);
        app().keymap = engine;
        let owner = drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                let mut menus = v.build_menu_bar();
                olo_kit::menu::resolve(&mut menus, true);
                assert!(menus.iter().flat_map(|m| &m.items).any(|item| matches!(item, olo_kit::MenuItem::Action(a) if a.enabled && a.command.as_ref() == "app.toggle_sidebar")));
                olo_kit::menu::menus_beginning(cx, menus);
                olo_kit::menu::shortcut_command(cx, &olo_kit::Keystroke::parse("ctrl-shift-b").unwrap())
            })
            .unwrap()
        });
        assert_eq!(owner.as_deref(), (!removed).then_some("app.toggle_sidebar"));
    }
}

#[test]
fn copy_shortcuts_reach_the_cursor_but_leave_literal_queries_alone() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::copy_shortcuts_reach_the_cursor_but_leave_literal_queries_alone") else { return };
    let profile = crate::test_dir::new("rex-copy-order-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let block = Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 12, &TerminalTheme::default())));
    let session = serde_json::from_value(json!({
        "session_id":"s", "revision":1, "active_window_id":"w",
        "windows":[{"window_id":"w", "focused_block_id":"b", "layers":[{
            "kind":"tiled", "layer_id":"tile", "blocks":[{"block_id":"b"}]
        }]}]
    }))
    .unwrap();
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.blocks.insert(BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() }, block.clone());
        let host = state.hosts.get_mut("local").unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Work".into() });
        host.sessions.insert("s".into(), session);
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.message(WinMsg::SelectSession("local".into(), "s".into()), cx);
        })
        .unwrap()
    });
    let enter = || {
        let run = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command("pane.copy_mode.enter", None, cx)).unwrap());
        assert!(matches!(run, ProviderRun::Ready(Ok(_))));
        drawn(&desk.window, |_| ());
        assert!(block.lock().unwrap().copy_mode.is_some());
    };
    let key = |key: &'static str| {
        drawn(&desk.window, move |cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(5)).unwrap();
        drawn(&desk.window, |_| ());
    };
    let binding = |chord: &str| KeymapBinding { keys: vec![chord.into()], action: "pane.copy_mode.exit".into(), ..Default::default() };
    app().keymap.rebuild(&[binding("ctrl+b>x"), binding("v")], &[], &[]);
    enter();
    key("ctrl-b");
    assert!(app().keymap.pending());
    key("x->x");
    assert!(block.lock().unwrap().copy_mode.is_none());
    enter();
    key("/->/");
    key("v->v");
    assert_eq!(block.lock().unwrap().copy_mode.as_ref().unwrap().search_prompt.as_ref().unwrap().1, "v");
    key("escape");
    key("f->f");
    key("v->v");
    assert!(block.lock().unwrap().copy_mode.is_some());
    key("v->v");
    assert!(block.lock().unwrap().copy_mode.is_none());
}

#[test]
fn hosted_command_shift_searches_backwards_then_enters_copy_mode() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::hosted_command_shift_searches_backwards_then_enters_copy_mode") else { return };
    let profile = crate::test_dir::new("rex-shift-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    olo_kit_base::keys::set(&olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Mac));
    let (control, _replies) = desk.hub.rt.block_on(desk.hub.test_requests());
    let target = crate::hub::files::install_test_pane(&desk.hub, control);
    let block = {
        let mut state = desk.hub.state.lock().unwrap();
        state.host_order = vec!["local".into(), target.host_key.clone()];
        let host = state.hosts.get_mut(&target.host_key).unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: target.session_id.clone(), label: "Keys".into() });
        state.blocks[&target].clone()
    };
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession(target.host_key, target.session_id), cx)).unwrap();
    });
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| v.local_action("terminal.find", cx)).unwrap();
    });
    assert!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.find_field.as_ref().unwrap().is_focused(cx)).unwrap()));
    let first = {
        let mut b = block.lock().unwrap();
        b.terminal.vt_write(b"needle one\r\nneedle two\r\nneedle three");
        b.search.set_needle(Some("needle")).unwrap();
        b.search.run().unwrap();
        assert_eq!(b.search.total_matches(), 3);
        assert!(b.search.select_next().unwrap());
        let first = b.search.selected_index().unwrap();
        assert!(b.search.select_next().unwrap());
        assert_ne!(b.search.selected_index(), Some(first));
        first
    };
    let binding = |keys: &str, action: &str| KeymapBinding { keys: vec![keys.into()], action: action.into(), ..Default::default() };
    app().keymap.rebuild(&[binding("shift+cmd+g", "client.find.previous"), binding("shift+cmd+c", "pane.copy_mode.enter")], &[], &[]);
    let command = |keys: &'static str| {
        drawn(&desk.window, move |cx| cx.headless_command_key(keys)).recv_timeout(Duration::from_secs(5)).unwrap();
        drawn(&desk.window, |_| ());
    };
    command("ctrl-shift-g");
    assert_eq!(block.lock().unwrap().search.selected_index(), Some(first));
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::FindClose, cx)).unwrap());
    command("ctrl-c");
    assert!(block.lock().unwrap().copy_mode.is_none());
    command("ctrl-shift-c");
    assert!(block.lock().unwrap().copy_mode.is_some());
    drawn(&desk.window, |cx| cx.headless_key("l->l")).recv_timeout(Duration::from_secs(5)).unwrap();
    drawn(&desk.window, |_| ());
    assert!(block.lock().unwrap().copy_mode.is_some());
    drawn(&desk.window, |cx| cx.headless_key("escape")).recv_timeout(Duration::from_secs(5)).unwrap();
    drawn(&desk.window, |_| ());
    assert!(block.lock().unwrap().copy_mode.is_none());
}

#[test]
fn a_shell_broadcast_skips_browser_and_viewer_input_in_a_mixed_tab() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::a_shell_broadcast_skips_browser_and_viewer_input_in_a_mixed_tab") else { return };
    let profile = crate::test_dir::new("rex-broadcast-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    crate::ui::client_tests::select_copy_test_pane(&desk);
    let key = |id: &str| BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: id.into() };
    {
        let mut state = desk.hub.state.lock().unwrap();
        for (id, creator, flavor) in [("files", "fs", "browser"), ("image", "viewer", "file"), ("later", "terminal", "shell")] {
            let name = format!("com.superlogical.{creator}");
            let mut block = crate::hub::BlockRuntime::new(40, 12, &state.active_theme());
            block.creator_name = name.clone();
            block.data_connected = true;
            block.input_ready = true;
            state.blocks.insert(key(id), Arc::new(Mutex::new(block)));
            let view = state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
            view.active_window_id = Some("W".into());
            view.windows[0].focused_block_id = Some("B".into());
            view.windows[0].layers[0].blocks.push(olo_rex_client::BlockInfo {
                block_id: id.into(),
                creator_name: name.clone(),
                flavor: format!("{name}.{flavor}"),
                ui: vec!["terminal".into()],
                ..Default::default()
            });
        }
        let view = state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
        view.windows[0].layers[0].layout = serde_json::from_value(json!({"split":{
            "split_id":"row","direction":"vertical","ratio":0.5,
            "before":{"split":{"split_id":"top","direction":"horizontal","ratio":0.5,"before":{"block_id":"B"},"after":{"block_id":"files"}}},
            "after":{"split":{"split_id":"bottom","direction":"horizontal","ratio":0.5,"before":{"block_id":"image"},"after":{"block_id":"later"}}}
        }}))
        .unwrap();
    }
    app().broadcast_windows.insert(("work".into(), "S".into(), "W".into()));
    let mut writes = desk.hub.test_terminal_writes("work");
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            assert_eq!(v.input_target_blocks(&key("B")), [key("B"), key("later")]);
            assert!(v.input_target_blocks(&key("files")).is_empty());
            assert!(v.input_target_blocks(&key("image")).is_empty());
            let press = KeyDownEvent { keystroke: olo_kit::Keystroke::parse("j->j").unwrap(), is_held: false };
            v.handle_terminal_key(&press, cx);
            v.insert_text("雪", cx);
        })
        .unwrap();
    });
    assert_eq!(writes(), [json!(["S", "B", "j"]), json!(["S", "later", "j"]), json!(["S", "B", "雪"]), json!(["S", "later", "雪"]),]);

    // The focused shell uses plain keys. Its sibling requested application
    // cursor keys and kitty reports for modified keys.
    desk.hub.state.lock().unwrap().blocks[&key("later")].lock().unwrap().terminal.vt_write(b"\x1b[?1h\x1b[>1u");
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            for chord in ["ctrl-enter", "up"] {
                let press = KeyDownEvent { keystroke: olo_kit::Keystroke::parse(chord).unwrap(), is_held: false };
                v.handle_terminal_key(&press, cx);
            }
        })
        .unwrap();
    });
    let enter = json!({"key":"enter","mods":"ctrl","action":"press","text":"","consumed_mods":"","composing":false,"unshifted_codepoint":0});
    assert_eq!(writes(), [json!(["S", "B", "\r"]), json!(["S", "later", enter]), json!(["S", "B", "\x1b[A"]), json!(["S", "later", "\x1bOA"])]);
}

#[test]
fn an_unbound_browser_key_reaches_its_provider_once_with_text_and_release() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::an_unbound_browser_key_reaches_its_provider_once_with_text_and_release") else { return };
    let profile = crate::test_dir::new("rex-provider-key-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let (control, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(75)));
    let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() };
    let session = serde_json::from_value(json!({
        "session_id":"s", "revision":1, "active_window_id":"w",
        "windows":[{"window_id":"w","focused_block_id":"b","layers":[{
            "kind":"tiled","layer_id":"tile","blocks":[{
                "block_id":"b","owner":control.client_id(),"ui":["terminal"],
                "creator_name":"com.superlogical.fs","flavor":"com.superlogical.fs.browser"
            }]
        }]}]
    }))
    .unwrap();
    {
        let mut state = desk.hub.state.lock().unwrap();
        let mut block = crate::hub::BlockRuntime::new(40, 12, &TerminalTheme::default());
        block.creator_name = "com.superlogical.fs".into();
        block.data_connected = true;
        block.input_ready = true;
        state.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        let host = state.hosts.get_mut("local").unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Browser".into() });
        host.sessions.insert("s".into(), session);
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "s".into()), cx)).unwrap();
    });
    desk.hub.test_action_queue(&control);
    app().broadcast_windows.insert(("local".into(), "s".into(), "w".into()));
    app().keymap.rebuild(&[], &[], &[]);
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            assert_eq!(v.focused_block_key().as_ref(), Some(&key));
            let mut pressed = KeyDownEvent { keystroke: olo_kit::Keystroke::parse("j->j").unwrap(), is_held: false };
            v.handle_terminal_key(&pressed, cx);
            pressed.is_held = true;
            v.handle_terminal_key(&pressed, cx);
            v.insert_text("山川", cx);
        })
        .unwrap();
    });
    // Keep the browser's physical press down while a shell gains focus.
    // A repeat must reach neither pane. Send the release to the browser once.
    {
        let mut state = desk.hub.state.lock().unwrap();
        let mut shell = crate::hub::BlockRuntime::new(40, 12, &TerminalTheme::default());
        shell.data_connected = true;
        shell.input_ready = true;
        let shell_key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "shell".into() };
        state.blocks.insert(shell_key, Arc::new(Mutex::new(shell)));
        let tab = &mut state.hosts.get_mut("local").unwrap().sessions.get_mut("s").unwrap().windows[0];
        tab.layers[0].blocks.push(olo_rex_client::BlockInfo {
            block_id: "shell".into(),
            owner: Some(control.client_id().unwrap().to_owned()),
            creator_name: "com.superlogical.terminal".into(),
            flavor: "com.superlogical.terminal.shell".into(),
            ui: vec!["terminal".into()],
            ..Default::default()
        });
        tab.layers[0].layout = serde_json::from_value(json!({"split":{
            "split_id":"pair","direction":"horizontal","ratio":0.5,
            "before":{"block_id":"b"},"after":{"block_id":"shell"}
        }}))
        .unwrap();
        tab.focused_block_id = Some("shell".into());
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            assert_eq!(v.focused_block_key().unwrap().block_id, "shell");
            v.focus.focus(cx);
        })
        .unwrap();
    });
    let keystroke = || olo_kit::Keystroke::parse("j->j").unwrap();
    let repeat = KeyDownEvent { keystroke: keystroke(), is_held: true };
    drawn(&desk.window, move |cx| cx.headless_key_event(repeat)).recv_timeout(Duration::from_secs(3)).unwrap();
    for _ in 0..2 {
        let up = olo_kit::KeyUpEvent { keystroke: keystroke() };
        drawn(&desk.window, move |cx| cx.headless_key_event(up)).recv_timeout(Duration::from_secs(3)).unwrap();
    }
    drawn(&desk.window, |_| ());
    let source = Source::capture(&desk.hub.state.lock().unwrap(), "local").unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    assert!(desk.hub.queue_client_action(&source, async move {
        let _ = tx.send(());
    }));
    desk.hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), async {
            for (phase, text) in [("press", "j"), ("repeat", "j"), ("paste", "山川"), ("release", "")] {
                let (request, reply) = loop {
                    let (request, reply) = requests.recv().await.unwrap();
                    if request["method"] != "com.superlogical.terminal.resize" {
                        break (request, reply);
                    }
                    let _ = reply.send(json!({}));
                };
                assert_eq!(request["method"], "block.event");
                let payload = &request["payload"];
                assert_eq!(payload["session_id"], "s");
                assert_eq!(payload["block_id"], "b");
                let event = &payload["event"];
                assert_eq!(event["payload"]["text"], text);
                if phase == "paste" {
                    assert_eq!(event["type"], "paste");
                } else {
                    assert_eq!(event["type"], "key");
                    assert_eq!(event["payload"]["action"], phase);
                    assert_eq!(event["payload"]["key"], "key_j");
                    assert_eq!(event["payload"]["unshifted_codepoint"], 106);
                }
                reply.send(json!({})).unwrap();
            }
            rx.await.unwrap();
        })
        .await
        .unwrap();
    });
}

#[test]
fn a_forwarded_key_releases_once_on_focus_loss_before_key_up() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::shortcuts::tests::a_forwarded_key_releases_once_on_focus_loss_before_key_up") else { return };
    let profile = crate::test_dir::new("rex-key-release-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let (control, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(75)));
    // The focused pane already belongs to the client sending this key.
    let owner = control.client_id().expect("The test client needs an ID.");
    let session = serde_json::from_value(json!({
        "session_id":"s", "revision":1, "active_window_id":"w",
        "windows":[{"window_id":"w", "focused_block_id":"b", "layers":[{
            "kind":"tiled", "layer_id":"tile", "blocks":[{"block_id":"b","owner":owner}]
        }]}]
    }))
    .unwrap();
    {
        let mut state = desk.hub.state.lock().unwrap();
        let block = crate::hub::BlockRuntime::new(40, 12, &TerminalTheme::default());
        state.blocks.insert(BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() }, Arc::new(Mutex::new(block)));
        let host = state.hosts.get_mut("local").unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Keys".into() });
        host.sessions.insert("s".into(), session);
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "s".into()), cx)).unwrap();
    });
    desk.hub.test_action_queue(&control);
    let binding = KeymapBinding { keys: vec!["ctrl+b".into(), "v".into()], action: "client.key.forward".into(), ..Default::default() };
    app().keymap.rebuild(&[binding], &[], &[]);
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            let first = KeyDownEvent { keystroke: olo_kit::Keystroke::parse("ctrl-b").unwrap(), is_held: false };
            assert!(v.configured_key(&first, false, cx));
            v.release_configured_key(&olo_kit::KeyUpEvent { keystroke: first.keystroke }, cx);
            assert!(app().keymap.pending());
            let mut last = KeyDownEvent { keystroke: olo_kit::Keystroke::parse("v->v").unwrap(), is_held: false };
            assert!(v.configured_key(&last, false, cx));
            last.is_held = true;
            assert!(v.configured_key(&last, false, cx));
            v.window_activated(false, cx);
            assert!(v.configured_key(&last, false, cx));
        })
        .unwrap();
    });

    // The mock peer must see the release even if the original key-up was
    // lost to a different window. Drain the queue again after a late key-up.
    let barrier = || {
        let source = Source::capture(&desk.hub.state.lock().unwrap(), "local").unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert!(desk.hub.queue_client_action(&source, async move {
            let _ = tx.send(());
        }));
        rx
    };
    let released = barrier();
    desk.hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            for (phase, text) in [("press", "v"), ("repeat", "v"), ("release", "")] {
                // The window can finish sizing the terminal before or
                // between these keys. Acknowledge that pane's resize.
                let (request, reply) = loop {
                    let (request, reply) = requests.recv().await.unwrap();
                    if request["method"] != "com.superlogical.terminal.resize" {
                        break (request, reply);
                    }
                    assert_eq!(request["payload"]["session_id"], "s");
                    assert_eq!(request["payload"]["block_id"], "b");
                    let _ = reply.send(json!({}));
                };
                assert_eq!(request["method"], "client.key");
                let payload = &request["payload"];
                assert_eq!(payload["session_id"], "s");
                assert_eq!(payload["block_id"], "b");
                assert_eq!(payload["prefix"], json!(["ctrl+b"]));
                assert_eq!(payload["key"]["key"], "key_v");
                assert_eq!(payload["key"]["action"], phase);
                assert_eq!(payload["key"]["text"], text);
                reply.send(json!({"handled":phase != "release"})).unwrap();
            }
            released.await.unwrap();
        })
        .await
        .unwrap();
    });
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.release_configured_key(&olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("v").unwrap() }, cx);
        })
        .unwrap();
    });
    desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), barrier()).await.unwrap().unwrap() });
    assert!(requests.try_recv().is_err());
}

#[test]
fn legacy_shortcut_names_keep_their_commands_and_arguments() {
    let Some(_desk) = crate::ui::client_tests::Desk::open_otalk("ui::shortcuts::tests::legacy_shortcut_names_keep_their_commands_and_arguments") else { return };
    // Resolve the binding without sending its command to the workspace.
    let key = KeyDownEvent { keystroke: olo_kit::Keystroke::parse("ctrl-f8").unwrap(), is_held: false };
    let mut seen = HashSet::new();
    let mut check = |old: &str, current: &str, args: Option<Value>| {
        assert!(seen.insert(old.to_owned()), "{old} listed twice");
        let binding = KeymapBinding { keys: vec!["ctrl+f8".into()], action: old.into(), ..Default::default() };
        let mut engine = KeymapEngine::new(&[binding], &[], &[]);
        let matched = engine.handle_event(&key, false, None, Some("com.superlogical.terminal"), |_, _| true);
        let KeyMatch::Execute { target: KeyTarget::Client, action, args: actual, .. } = matched else { panic!("{old} did not match a local command") };
        let decoded = keymap::decode_action(&action, actual).unwrap_or_else(|e| panic!("{old} failed to decode: {e}"));
        assert_eq!(decoded.id, current, "{old}");
        assert_eq!(decoded.args, args, "{old}");
        assert_eq!(decoded.provider, keymap::action_spec(current).unwrap().provider, "{old}");
    };
    for (old, current) in [
        ("app.new_window", "client.window.new"),
        ("app.close_window", "client.window.close"),
        ("app.settings", "client.settings"),
        ("app.diagnostics", "client.diagnostics"),
        ("app.pair_device", "client.pair_device"),
        ("app.add_host", "client.host.add"),
        ("window.new", "client.tab.new"),
        ("window.close", "client.tab.close"),
        ("window.rename", "client.tab.rename"),
        ("window.next", "client.tab.next"),
        ("window.previous", "client.tab.previous"),
        ("back", "client.navigate.back"),
        ("forward", "client.navigate.forward"),
        ("layer.new_floating", "pane.new_floating"),
        ("pane.zoom_toggle", "pane.zoom"),
        ("app.view_activity", "pane.view_activity"),
        ("terminal.paste", "pane.paste"),
        ("terminal.copy", "pane.copy"),
        ("terminal.select_all", "pane.select_all"),
        ("terminal.prompt_prev", "client.prompt.previous"),
        ("terminal.prompt_next", "client.prompt.next"),
        ("terminal.scroll_page_up", "client.scroll.page_up"),
        ("terminal.scroll_page_down", "client.scroll.page_down"),
        ("terminal.scroll_top", "client.scroll.top"),
        ("terminal.scroll_bottom", "client.scroll.bottom"),
        ("files.quick_look", "client.quick_look"),
        ("terminal.find", "client.find.open"),
        ("terminal.find_next", "client.find.next"),
        ("terminal.find_previous", "client.find.previous"),
        ("terminal.font_increase", "client.font.increase"),
        ("terminal.font_decrease", "client.font.decrease"),
        ("terminal.font_reset", "client.font.reset"),
        ("app.toggle_sidebar", "client.sidebar.toggle"),
        ("app.reload_config", "client.config.reload"),
    ] {
        check(old, current, None);
    }
    for (old, current, direction) in [
        ("window.move_left", "client.tab.move.backward", "backward"),
        ("window.move_right", "client.tab.move.forward", "forward"),
        ("pane.split_right", "pane.split.right", "right"),
        ("pane.split_down", "pane.split.down", "down"),
        ("pane.split_best_fit", "pane.split.auto", "auto"),
        ("pane.focus_left", "pane.focus.left", "left"),
        ("pane.focus_right", "pane.focus.right", "right"),
        ("pane.focus_up", "pane.focus.up", "up"),
        ("pane.focus_down", "pane.focus.down", "down"),
    ] {
        check(old, current, Some(json!({"direction":direction})));
    }
    for i in 1..=9 {
        check(&format!("window.select_{i}"), "client.tab.goto", Some(json!({"index":i})));
    }
    let aliases: HashSet<_> = keymap::action_catalog().iter().flat_map(|spec| spec.aliases.iter().map(|s| s.to_string())).collect();
    assert_eq!(seen, aliases);
}
