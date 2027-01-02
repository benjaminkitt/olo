//! Observe Olo's terminal fallback without claiming the Mac client's
//! replacement arguments, which its public shortcut list omits.
use super::*;

// headless_active posts to the display thread. Its activation can
// reach the window after the next draw. Standalone Rex routes keys
// to the selected pane and has no hosted terminal_focus record.
fn activate_selected_pane(desk: &Desk, pane: &Arc<Mutex<crate::hub::BlockRuntime>>) -> BlockKey {
    drawn(&desk.window, |cx| cx.headless_active(true));
    olo_kit::lint::until_drawn(&desk.window, "the selected Rex pane to receive keys", |view: &mut RexWindow, cx| view.window_active && view.focus.is_focused(cx) && view.terminals_shown.get());
    let key = drawn(&desk.window, |cx| {
        cx.update_main_view(|view: &mut RexWindow, cx| {
            assert!(view.focus.is_focused(cx) && view.window_active && view.terminals_shown.get());
            view.focused_block_key().unwrap()
        })
        .unwrap()
    });
    assert!(Arc::ptr_eq(pane, &desk.hub.state.lock().unwrap().blocks[&key]));
    key
}

// The right Control, as app_server sends the command key to an app.
fn command(desk: &Desk, chord: &'static str) {
    drawn(&desk.window, move |cx| cx.headless_command_key(chord)).recv_timeout(WAIT).unwrap();
    drawn(&desk.window, |_| ());
}

// A key that Rex encodes for the program.
fn press(key: &str, mods: &str, codepoint: u32) -> Value {
    json!({"key":key, "mods":mods, "action":"press", "text":"", "consumed_mods":"", "composing":false, "unshifted_codepoint":codepoint})
}

#[test]
fn input_after_new_tab_waits_for_that_tabs_terminal() {
    let Some(desk) = Desk::open("key_input::input_after_new_tab_waits_for_that_tabs_terminal") else { return };
    let initial = select_copy_test_pane(&desk);
    let mut finish = desk.hub.test_tab_creation("work");
    let mut writes = desk.hub.test_terminal_writes("work");
    {
        let mut st = desk.hub.state.lock().unwrap();
        let view = st.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
        view.active_window_id = Some("W".into());
        view.windows[0].focused_block_id = Some("B".into());
    }
    activate_selected_pane(&desk, &initial);
    let publish = |window: &str, block: &str, ready: bool| {
        let mut st = desk.hub.state.lock().unwrap();
        let mut pane = crate::hub::BlockRuntime::new(80, 24, &st.active_theme());
        pane.data_connected = ready;
        pane.input_ready = ready;
        let pane = Arc::new(Mutex::new(pane));
        let view = st.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
        let mut tab = view.windows[0].clone();
        tab.window_id = window.into();
        tab.focused_block_id = Some(block.into());
        tab.layers[0].blocks[0].block_id = block.into();
        tab.layers[0].layer_id = format!("layer-{window}");
        view.windows.push(tab);
        view.active_window_id = Some(window.into());
        st.blocks.insert(BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: block.into() }, pane.clone());
        pane
    };
    let type_early = || {
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                v.execute_action("window.new", None, cx);
                v.insert_text("echo test", cx);
                v.handle_terminal_key(&KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held: false }, cx);
            })
            .unwrap();
        });
    };
    let refresh = || drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Redraw, cx)).unwrap());
    type_early();
    assert!(writes().is_empty(), "the old pane received input for the new tab");
    let new_pane = publish("W2", "new", false);
    finish(Some("W2"));
    refresh();
    assert!(writes().is_empty());
    {
        let mut pane = new_pane.lock().unwrap();
        pane.input_ready = true;
        pane.data_connected = true;
    }
    refresh();
    refresh();
    assert_eq!(writes(), [json!(["S", "new", "echo test"]), json!(["S", "new", "\r"])]);
    // One key was let go before the tab was ready. The next was
    // still held when the window lost focus, so its release went away.
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.execute_action("window.new", None, cx);
            let keystroke = olo_kit::Keystroke::parse("ctrl-r").unwrap();
            v.handle_terminal_key(&KeyDownEvent { keystroke: keystroke.clone(), is_held: false }, cx);
            v.release_configured_key(&olo_kit::KeyUpEvent { keystroke: keystroke.clone() }, cx);
            v.handle_terminal_key(&KeyDownEvent { keystroke, is_held: false }, cx);
            v.window_activated(false, cx);
            v.window_activated(true, cx);
        })
        .unwrap();
    });
    assert!(writes().is_empty(), "the old pane received a key for the next tab");
    let next = publish("W2keys", "keys", false);
    finish(Some("W2keys"));
    refresh();
    {
        let mut pane = next.lock().unwrap();
        pane.terminal.vt_write(b"\x1b[>11u");
        pane.input_ready = true;
        pane.data_connected = true;
    }
    refresh();
    refresh();
    let pair = writes();
    assert_eq!(pair.len(), 4, "the new terminal did not receive both whole keys: {pair:?}");
    for (packet, action) in pair.iter().zip(["press", "release", "press", "release"]) {
        assert_eq!(packet[1], "keys");
        assert_eq!(packet[2]["key"], "key_r");
        assert_eq!(packet[2]["action"], action);
    }
    // Switching away while the new terminal attaches cancels delivery,
    // including if the person later returns to that tab.
    type_early();
    let late = publish("W3", "late", false);
    finish(Some("W3"));
    refresh();
    let select = |window: &str| {
        desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().active_window_id = Some(window.into());
        refresh();
    };
    select("W");
    {
        let mut pane = late.lock().unwrap();
        pane.input_ready = true;
        pane.data_connected = true;
    }
    select("W3");
    assert!(writes().is_empty(), "switching away left a command queued");

    // An oversized input discards its prefix and Return as well.
    type_early();
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.insert_text(&"x".repeat(65_536), cx)).unwrap());
    publish("W4", "large", true);
    finish(Some("W4"));
    refresh();
    assert!(writes().is_empty(), "a partial command was sent");

    type_early();
    let (replacement, _wire) = desk.hub.rt.block_on(desk.hub.test_requests());
    desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(replacement);
    publish("W5", "replacement", true);
    finish(Some("W5"));
    refresh();
    assert!(writes().is_empty(), "another connection inherited a command");

    type_early();
    finish(None);
    refresh();
    assert!(writes().is_empty(), "a failed creation replayed the input");

    // A stream can disappear and come back under the same block ID.
    type_early();
    let pending = publish("W6", "reused", false);
    finish(Some("W6"));
    refresh();
    {
        let mut st = desk.hub.state.lock().unwrap();
        let mut pane = crate::hub::BlockRuntime::new(80, 24, &st.active_theme());
        pane.data_connected = true;
        pane.input_ready = true;
        let key = BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: "reused".into() };
        let prior = st.blocks.insert(key, Arc::new(Mutex::new(pane))).unwrap();
        assert!(Arc::ptr_eq(&prior, &pending));
    }
    refresh();
    assert!(writes().is_empty(), "a replacement terminal inherited a command");
}

#[test]
fn a_kitty_program_in_the_selected_rex_pane_gets_the_unbound_terminal_chord() {
    use olo_protocol::{KeyboardProfile, Platform};
    let Some(desk) = Desk::open("key_input::a_kitty_program_in_the_selected_rex_pane_gets_the_unbound_terminal_chord") else { return };
    let block = select_copy_test_pane(&desk);
    block.lock().unwrap().terminal.vt_write(b"\x1b[>11u");
    let key = activate_selected_pane(&desk, &block);
    let mut writes = desk.hub.test_terminal_writes(&key.host_key);
    let mut missing = Vec::new();
    for platform in Platform::ALL {
        olo_kit_base::keys::set(&KeyboardProfile::builtin(platform));
        let windows = platform == Platform::Windows;
        for (chord, name, mods) in [
            (if windows { "ctrl-pageup" } else { "ctrl-shift-pageup" }, "page_up", "ctrl"),
            (if windows { "ctrl-pagedown" } else { "ctrl-shift-pagedown" }, "page_down", "ctrl"),
            ("ctrl-shift-home", "home", "shift+ctrl"),
            ("ctrl-shift-r", "key_r", if windows { "shift+ctrl" } else { "ctrl" }),
            (if windows { "ctrl-alt-r" } else { "ctrl-alt-shift-r" }, "key_r", "ctrl+alt"),
        ] {
            if windows || name == "home" {
                desk.key(chord);
            } else {
                command(&desk, chord);
            }
            let got = writes();
            let press = got.first().unwrap_or_else(|| panic!("missing {platform:?} {chord}"));
            assert_eq!(press[0], key.session_id);
            assert_eq!(press[1], key.block_id);
            assert_eq!(press[2]["action"], "press");
            assert_eq!(press[2]["key"], name, "{platform:?} {chord}");
            assert_eq!(press[2]["mods"], mods, "{platform:?} {chord}");
            let mut release = press.clone();
            release[2]["action"] = json!("release");
            if got[1..] != [release] {
                missing.push((platform, chord, got));
            }
        }
    }
    assert!(missing.is_empty(), "unmatched keys at the terminal writer: {missing:?}");
}

#[test]
fn a_rex_kitty_press_ends_on_focus_loss_and_never_moves_to_the_next_pane() {
    let Some(desk) = Desk::open("key_input::a_rex_kitty_press_ends_on_focus_loss_and_never_moves_to_the_next_pane") else { return };
    olo_kit_base::keys::set(&olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Mac));
    let original = select_copy_test_pane(&desk);
    original.lock().unwrap().terminal.vt_write(b"\x1b[>11u");
    let key = activate_selected_pane(&desk, &original);
    let mut writes = desk.hub.test_terminal_writes(&key.host_key);
    let event = |step: &'static str| {
        drawn(&desk.window, move |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                let keystroke = olo_kit::Keystroke::parse("ctrl-r").unwrap();
                match step {
                    "leave" => v.window_activated(false, cx),
                    "return" => v.window_activated(true, cx),
                    "up" => v.release_configured_key(&olo_kit::KeyUpEvent { keystroke }, cx),
                    _ => v.handle_terminal_key(&KeyDownEvent { keystroke, is_held: step == "repeat" }, cx),
                }
            })
            .unwrap();
        });
    };
    let actions = |got: Vec<Value>| got.into_iter().map(|v| v[2]["action"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    event("down");
    event("repeat");
    event("leave");
    let old = actions(writes());
    event("return");
    event("repeat");
    event("up");
    let late = actions(writes());
    event("down");
    assert_eq!(actions(writes()), ["press"]);
    {
        let mut state = desk.hub.state.lock().unwrap();
        let mut next = crate::hub::BlockRuntime::new(80, 24, &state.active_theme());
        next.data_connected = true;
        next.input_ready = true;
        next.terminal.vt_write(b"\x1b[>11u");
        let prior = state.blocks.insert(key.clone(), Arc::new(Mutex::new(next))).unwrap();
        assert!(Arc::ptr_eq(&prior, &original));
    }
    event("repeat");
    event("up");
    let reused = actions(writes());
    event("down");
    assert_eq!(actions(writes()), ["press"]);
    let mut reconnected = desk.hub.test_terminal_writes("work");
    event("repeat");
    event("up");
    let replaced = actions(reconnected());
    assert_eq!((old, late, reused, replaced), (vec!["press".to_owned(), "repeat".to_owned(), "release".to_owned()], vec![], vec![], vec![]));
}

#[test]
fn the_focused_pane_receives_word_keys_or_structured_keys_as_requested() {
    let Some(desk) = Desk::open_otalk("key_input::the_focused_pane_receives_word_keys_or_structured_keys_as_requested") else { return };
    olo_kit_base::keys::set(&olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Mac));
    let block = select_copy_test_pane(&desk);
    let owner = {
        let mut b = block.lock().unwrap();
        b.data_connected = true;
        b.input_ready = true;
        b.frame.owner
    };
    drawn(&desk.window, |cx| cx.headless_active(true));
    olo_kit::lint::until_drawn(&desk.window, "a focused terminal", |view: &mut RexWindow, cx| view.focus.is_focused(cx) && view.terminal_focus.is_some());
    let key = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap()).unwrap());
    assert!(Arc::ptr_eq(&block, &desk.hub.state.lock().unwrap().blocks[&key]));
    let mut writes = desk.hub.test_terminal_writes(&key.host_key);
    for (sequence, flags) in [(b"".as_slice(), 0), (b"\x1b[>1u".as_slice(), 1), (b"\x1b[<u".as_slice(), 0)] {
        block.lock().unwrap().terminal.vt_write(sequence);
        let word = |text: &str, name: &str, mods: &str| if flags == 0 { json!(text) } else { press(name, mods, 0) };
        // The command key goes by the line. Control and Alt go by words.
        for (commanded, chord, expected) in [
            (true, "ctrl-left", json!("\x1b[H")),
            (true, "ctrl-right", json!("\x1b[F")),
            (true, "ctrl-backspace", press("key_u", "ctrl", 117)),
            (false, "ctrl-left", word("\x1b[1;5D", "arrow_left", "ctrl")),
            (false, "alt-left", word("\x1bb", "arrow_left", "alt")),
            (false, "alt-right", word("\x1bf", "arrow_right", "alt")),
        ] {
            let (focused, current, connection) = drawn(&desk.window, |cx| {
                cx.update_main_view(|v: &mut RexWindow, cx| {
                    assert!(v.focus.is_focused(cx) && v.window_active && v.terminals_shown.get());
                    let target = v.terminal_focus.as_ref().unwrap();
                    (target.key.clone(), target.owner, target.control.clone())
                })
                .unwrap()
            });
            assert!(connection.same_connection(&desk.ctrl));
            assert_eq!(focused, key);
            assert_eq!(current, owner);
            {
                let b = block.lock().unwrap();
                assert_eq!(b.frame.owner, owner);
                assert!(b.copy_mode.is_none());
                assert_eq!(b.terminal.kitty_keyboard_flags(), flags);
            }
            assert!(app().keymap.active_mode_name().is_none());
            assert!(!app().keymap.pending());
            if commanded {
                command(&desk, chord);
            } else {
                desk.key(chord);
            }
            assert_eq!(writes(), [json!([key.session_id, key.block_id, expected])], "{chord} with flags {flags}");
        }
    }

    // The command key can be up before Backspace is. A repeat then must not
    // go on as Ctrl+Backspace.
    command(&desk, "ctrl-backspace");
    writes();
    let repeat = KeyDownEvent { keystroke: olo_kit::Keystroke::parse("ctrl-backspace").unwrap(), is_held: true };
    drawn(&desk.window, move |cx| cx.headless_key_event(repeat)).recv_timeout(WAIT).unwrap();
    drawn(&desk.window, |_| ());
    assert_eq!(writes(), [json!([key.session_id, key.block_id, "\x15"])]);
}

#[test]
fn clearing_a_line_reaches_every_shell_and_a_browser_keeps_its_command_keys() {
    let Some(desk) = Desk::open_otalk("key_input::clearing_a_line_reaches_every_shell_and_a_browser_keeps_its_command_keys") else { return };
    olo_kit_base::keys::set(&olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Mac));
    let (control, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(75)));
    select_copy_test_pane(&desk);
    {
        let mut state = desk.hub.state.lock().unwrap();
        for (id, creator, kind) in [("files", "com.superlogical.fs", "browser"), ("other", "com.superlogical.terminal", "shell")] {
            let mut pane = crate::hub::BlockRuntime::new(40, 12, &state.active_theme());
            pane.creator_name = creator.into();
            pane.data_connected = true;
            pane.input_ready = true;
            state.blocks.insert(BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: id.into() }, Arc::new(Mutex::new(pane)));
            let view = state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
            view.windows[0].layers[0].blocks.push(olo_rex_client::BlockInfo {
                block_id: id.into(),
                creator_name: creator.into(),
                flavor: format!("{creator}.{kind}"),
                ui: vec!["terminal".into()],
                ..Default::default()
            });
        }
        let view = state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
        view.active_window_id = Some("W".into());
        view.windows[0].focused_block_id = Some("B".into());
        view.windows[0].layers[0].layout = serde_json::from_value(json!({"split": {
            "split_id": "row", "direction": "horizontal", "ratio": 0.3, "before": {"block_id": "B"}, "after": {"split": {
                "split_id": "rest", "direction": "horizontal", "ratio": 0.5, "before": {"block_id": "files"}, "after": {"block_id": "other"}
            }}
        }}))
        .unwrap();
    }
    drawn(&desk.window, |cx| cx.headless_active(true));
    olo_kit::lint::until_drawn(&desk.window, "a focused terminal", |v: &mut RexWindow, cx| v.focus.is_focused(cx) && v.terminal_focus.is_some());

    // A shell left out keeps its text, and runs it at the next Return.
    app().broadcast_windows.insert(("work".into(), "S".into(), "W".into()));
    let mut writes = desk.hub.test_terminal_writes("work");
    command(&desk, "ctrl-backspace");
    let clear = press("key_u", "ctrl", 117);
    assert_eq!(writes(), [json!(["S", "B", clear]), json!(["S", "other", clear])]);

    desk.hub.test_action_queue_on("work", &control);
    desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0].focused_block_id = Some("files".into());
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            assert_eq!(v.focused_block_key().unwrap().block_id, "files");
            v.focus.focus(cx);
            v.redraw_panes(cx);
        })
        .unwrap();
    });
    command(&desk, "ctrl-left");
    command(&desk, "ctrl-right");
    let keys = desk.hub.rt.block_on(async {
        let mut keys = Vec::new();
        while keys.len() < 4 {
            let (request, reply) = tokio::time::timeout(WAIT, requests.recv()).await.expect("keys for the browser").unwrap();
            let event = &request["payload"]["event"];
            if event["type"] == "key" {
                let key = &event["payload"];
                keys.push(json!([request["payload"]["block_id"], key["key"], key["mods"], key["action"]]));
            }
            let _ = reply.send(json!({}));
        }
        keys
    });
    let own = |key: &str, action: &str| json!(["files", key, "super", action]);
    assert_eq!(keys, [own("arrow_left", "press"), own("arrow_left", "release"), own("arrow_right", "press"), own("arrow_right", "release")]);
}

#[test]
fn setup_tab_and_composed_text_cannot_reach_a_broadcast_shell() {
    let Some(desk) = Desk::start("key_input::setup_tab_and_composed_text_cannot_reach_a_broadcast_shell", 346., 220., true) else { return };
    let shell = select_copy_test_pane(&desk);
    {
        let mut shell = shell.lock().unwrap();
        shell.data_connected = true;
        shell.input_ready = true;
    }
    drawn(&desk.window, |cx| cx.headless_active(true));
    olo_kit::lint::until_drawn(&desk.window, "a focused terminal", |v: &mut RexWindow, cx| v.focus.is_focused(cx) && v.terminal_focus.is_some());
    let mut writes = desk.hub.test_terminal_writes("work");
    desk.key("tab");
    assert_eq!(writes(), [json!(["S", "B", "\t"])]);

    {
        let mut state = desk.hub.state.lock().unwrap();
        let session = state.hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap();
        session.active_window_id = Some("W".into());
        let tab = &mut session.windows[0];
        tab.focused_block_id = Some("guide".into());
        tab.tiled_zoomed_block_id = Some("guide".into());
        let layer = &mut tab.layers[0];
        layer.blocks.push(olo_rex_client::BlockInfo {
            block_id: "guide".into(),
            creator_name: onboarding::CREATOR.into(),
            flavor: "com.superlogical.onboarding.onboarding".into(),
            ..Default::default()
        });
        layer.layout = serde_json::from_value(json!({"split": {
            "split_id": "pair", "direction": "horizontal", "ratio": 0.5, "before": {"block_id": "guide"}, "after": {"block_id": "B"}
        }}))
        .unwrap();
        let mut guide = crate::hub::BlockRuntime::new(40, 10, &state.active_theme());
        guide.creator_name = onboarding::CREATOR.into();
        guide.is_terminal = false;
        let key = BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: "guide".into() };
        state.blocks.insert(key, Arc::new(Mutex::new(guide)));
    }
    app().broadcast_windows.insert(("work".into(), "S".into(), "W".into()));
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            assert_eq!(v.focused_block_key().unwrap().block_id, "guide");
            v.focus.focus(cx);
            v.redraw_panes(cx);
        })
        .unwrap();
    });
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("ら".into())));
    // This workspace has no OTalk parent. Its guide offers the native
    // Get Started button in place of the editable page.
    let focused = || drawn(&desk.window, |cx| cx.agent_nodes().iter().any(|n| n.focused && n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == "Get Started…")));
    for _ in 0..16 {
        desk.key("tab");
        if focused() {
            break;
        }
    }
    assert!(writes().is_empty(), "the guide broadcast text or Tab to the shell");
    assert!(focused(), "Tab never reached the setup button");
    desk.key("shift-tab");
    desk.key("tab");
    assert!(focused());
    assert!(writes().is_empty());
}
