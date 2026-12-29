//! Observe Olo's terminal fallback without claiming the Mac client's
//! replacement arguments, which its public shortcut list omits.
use super::*;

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
    let event = |name, mods| {
        json!({
            "key":name, "mods":mods, "action":"press", "text":"", "consumed_mods":"", "composing":false, "unshifted_codepoint":0
        })
    };
    for (sequence, flags) in [(b"".as_slice(), 0), (b"\x1b[>1u".as_slice(), 1), (b"\x1b[<u".as_slice(), 0)] {
        block.lock().unwrap().terminal.vt_write(sequence);
        for (chord, name, plain) in [
            ("ctrl-backspace", "backspace", None),
            ("ctrl-left", "arrow_left", None),
            ("ctrl-right", "arrow_right", None),
            ("alt-left", "arrow_left", Some("\x1bb")),
            ("alt-right", "arrow_right", Some("\x1bf")),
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
            let expected = if let Some(text) = plain {
                desk.key(chord);
                if flags == 0 { json!(text) } else { event(name, "alt") }
            } else {
                drawn(&desk.window, move |cx| cx.headless_command_key(chord)).recv_timeout(WAIT).unwrap();
                drawn(&desk.window, |_| ());
                event(name, "ctrl")
            };
            assert_eq!(writes(), [json!([key.session_id, key.block_id, expected])], "{chord} with flags {flags}");
        }
    }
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
