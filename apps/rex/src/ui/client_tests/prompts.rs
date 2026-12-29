//! Exercise Rex prompt events with real workspace input and the reply channel
//! of the in-memory control connection. No desktop service handles these calls.

use super::*;

fn many() -> Value {
    let rows = (0..30).map(|n| json!({"id":format!("k{n}"),"title":format!("Group {n}")})).collect::<Vec<_>>();
    json!({"kind":"pick","title":"Choose a group","items":rows})
}

fn visible(desk: &Desk) -> Vec<String> {
    drawn(&desk.window, |cx| {
        cx.agent_nodes().iter().filter(|node| node.role == "Row" && node.name.as_ref().is_some_and(|n| n.starts_with("Group "))).filter_map(|node| Some(node.value.as_ref()?.to_string())).collect()
    })
}

fn wheel(desk: &Desk) {
    let at = drawn(&desk.window, |cx| cx.agent_nodes().iter().find(|node| node.role == "Row" && node.name.as_ref().is_some_and(|n| n.starts_with("Group "))).unwrap().bounds.center());
    drawn(&desk.window, move |cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(1600.)))).recv_timeout(WAIT).unwrap();
}

#[test]
fn the_wheel_reaches_the_last_choice_without_submitting_it() {
    let Some(mut desk) = Desk::open_sized("prompts::the_wheel_reaches_the_last_choice_without_submitting_it", 380., 234.) else { return };
    desk.grant(true);
    desk.prompt("wheel", many());
    assert!(!visible(&desk).iter().any(|id| id == "k29"));
    wheel(&desk);
    assert!(visible(&desk).iter().any(|id| id == "k29"));
    assert!(desk.replies.try_recv().is_err());
    desk.click("Group 29");
    assert_eq!(desk.reply("wheel")["result"], json!({"ids":["k29"]}));
}

#[test]
fn keyboard_pages_use_the_visible_rows_and_leave_free_text_alone() {
    let Some(mut desk) = Desk::open_sized("prompts::keyboard_pages_use_the_visible_rows_and_leave_free_text_alone", 380., 234.) else { return };
    desk.grant(true);
    desk.prompt("page", many());
    let rows = visible(&desk).len();
    assert!((1..10).contains(&rows));
    desk.key("pagedown");
    desk.key("enter");
    assert_eq!(desk.reply("page")["result"], json!({"ids":[format!("k{rows}")]}));
    let mut custom = many();
    custom["allow_other"] = true.into();
    custom["value"] = "Group".into();
    desk.prompt("custom", custom);
    wheel(&desk);
    desk.key("enter");
    assert_eq!(desk.reply("custom")["result"], json!({"text":"Group"}));
}

#[test]
fn filtered_multi_pick_remembers_hidden_choices_and_submits_ids_in_server_order() {
    let Some(mut desk) = Desk::open("prompts::filtered_multi_pick_remembers_hidden_choices_and_submits_ids_in_server_order") else { return };
    desk.grant(true);
    desk.prompt(
        "many",
        json!({"kind":"pick","title":"Choose teams","multiple":true,"items":[
            {"id":"second","title":"Alpha"},{"id":"extra","title":"Beta"},{"id":"first","title":"Zulu"}
        ]}),
    );
    desk.key("z->z");
    desk.key("ctrl-space");
    desk.key("backspace");
    desk.key("a->a");
    desk.click("Alpha");
    drawn(&desk.window, |cx| {
        let nodes = cx.agent_nodes();
        assert!(nodes.iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == "Alpha") && n.checked == Some(true)));
        assert!(!nodes.iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == "Zulu")));
        let count = olo_kit::tr!("{} selected", 2).to_string();
        assert!(nodes.iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == count.as_str())));
    });
    desk.key("enter");
    assert_eq!(desk.reply("many")["result"], json!({"ids":["second","first"]}));
}

#[test]
fn no_match_cannot_select_a_hidden_row_and_deleting_the_filter_recovers() {
    let Some(mut desk) = Desk::open("prompts::no_match_cannot_select_a_hidden_row_and_deleting_the_filter_recovers") else { return };
    desk.grant(true);
    desk.prompt("empty", many());
    desk.key("z->z");
    desk.key("enter");
    assert!(visible(&desk).is_empty());
    assert!(desk.replies.try_recv().is_err());
    desk.key("backspace");
    desk.key("enter");
    assert_eq!(desk.reply("empty")["result"], json!({"ids":["k0"]}));
}

#[test]
fn a_busy_or_missing_destination_does_not_cancel_another_clients_prompt() {
    let Some(mut desk) = Desk::open("prompts::a_busy_or_missing_destination_does_not_cancel_another_clients_prompt") else { return };
    desk.grant(true);
    desk.prompt("input", json!({"kind":"input","title":"Name","placeholder":"Type a label","confirm":"Keep"}));
    desk.prompt("overlap", many());
    assert_eq!(desk.reply("overlap")["error"]["code"], "not_supported");
    desk.event("client_prompt_requested", json!({"call_id":"absent","session_id":"other","block_id":"missing","prompt":many(),"timeout_ms":30000}));
    assert_eq!(desk.reply("absent")["error"]["code"], "not_supported");
    desk.key("a->a");
    desk.key("b->b");
    desk.click("Keep");
    assert_eq!(desk.reply("input")["result"], json!({"text":"ab"}));
}

#[test]
fn concurrent_script_prompts_follow_the_session_and_block_across_two_windows() {
    let Some(mut desk) = Desk::open("prompts::concurrent_script_prompts_follow_the_session_and_block_across_two_windows") else { return };
    let opened = desk.run("client.window.new");
    let id = WinId(opened["window_id"].as_u64().unwrap());
    let other = wins().map[&id].handle.clone();
    desk.grant(true);
    for (window, sid, bid) in [(&desk.window, "left", "one"), (&other, "right", "two")] {
        let view = serde_json::from_value(json!({
            "session_id":sid,"revision":1,"active_window_id":sid,
            "windows":[{"window_id":sid,"focused_block_id":bid,"layers":[{
                "kind":"tiled","layer_id":"tile","blocks":[{"block_id":bid}]
            }]}]
        }))
        .unwrap();
        {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("local").unwrap();
            host.session_summaries.push(olo_rex_client::SessionSummary { session_id: sid.into(), label: sid.into() });
            host.sessions.insert(sid.into(), view);
            let key = BlockKey { host_key: "local".into(), session_id: sid.into(), block_id: bid.into() };
            state.blocks.insert(key, Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 12, &TerminalTheme::default()))));
        }
        drawn(window, move |cx| {
            cx.update_main_view(|w: &mut RexWindow, cx| w.message(WinMsg::SelectSession("local".into(), sid.into()), cx)).unwrap();
        });
        drawn(window, |_| ());
    }
    let ask = |desk: &Desk, id: &str, session: Option<&str>, block: Option<&str>| {
        let mut request = json!({"call_id":id,"action":"choose_label","timeout_ms":30000,
            "prompt":{"kind":"input","title":"Choose a label","value":id}});
        if let Some(s) = session {
            request["session_id"] = json!(s);
        }
        if let Some(b) = block {
            request["block_id"] = json!(b);
        }
        desk.event("client_prompt_requested", request);
    };
    let shown = |window: &WindowHandle<RexWindow>| drawn(window, |cx| cx.update_main_view(|w: &mut RexWindow, _| w.overlay.as_ref().map(|o| (o.req.call_id.clone(), o.call.token))).unwrap());
    ask(&desk, "crossed", Some("left"), Some("two"));
    assert_eq!(desk.reply("crossed")["error"]["code"], "not_supported");
    assert!(shown(&desk.window).is_none() && shown(&other).is_none());
    ask(&desk, "Alpha", Some("left"), Some("one"));
    let (left, first) = shown(&desk.window).expect("The first prompt belongs in the left window");
    assert_eq!(left, "Alpha");
    assert!(shown(&other).is_none());
    ask(&desk, "Beta", None, Some("two"));
    let (right, second) = shown(&other).expect("The block identifies the right window");
    assert_eq!(right, "Beta");
    assert_ne!(first, second);
    other.messenger().send(WinMsg::ConfirmOverlay(first));
    desk.window.messenger().send(WinMsg::ConfirmOverlay(first));
    assert_eq!(desk.reply("Alpha")["result"], json!({"text":"Alpha"}));
    assert_eq!(shown(&other), Some(("Beta".into(), second)));
    desk.event("client_prompt_ended", json!({"call_id":"Alpha","reason":"answered"}));
    other.messenger().send(WinMsg::DismissOverlay(second));
    assert_eq!(desk.reply("Beta")["result"], json!({"cancelled":true}));
    ask(&desk, "Gamma", Some("right"), None);
    let (session_only, last) = shown(&other).expect("The session identifies the right window");
    assert_eq!(session_only, "Gamma");
    assert!(shown(&desk.window).is_none());
    other.messenger().send(WinMsg::ConfirmOverlay(last));
    assert_eq!(desk.reply("Gamma")["result"], json!({"text":"Gamma"}));
    assert!(desk.replies.try_recv().is_err());
    other.close();
}

#[test]
fn stale_pointer_and_end_messages_cannot_cancel_or_choose_the_new_prompt() {
    let Some(mut desk) = Desk::open("prompts::stale_pointer_and_end_messages_cannot_cancel_or_choose_the_new_prompt") else { return };
    desk.grant(true);
    desk.prompt("old", many());
    let token = drawn(&desk.window, |cx| cx.update_main_view(|w: &mut RexWindow, _| w.overlay.as_ref().unwrap().call.token).unwrap());
    desk.event("client_prompt_ended", json!({"call_id":"old","reason":"answered"}));
    desk.prompt("new", many());
    for message in [WinMsg::DismissOverlay(token), WinMsg::ChoosePrompt(token, "k0".into()), WinMsg::ConfirmOverlay(token), WinMsg::EndPrompt(token)] {
        desk.window.messenger().send(message);
    }
    desk.event("client_prompt_ended", json!({"call_id":"old","reason":"cancelled"}));
    assert!(!visible(&desk).is_empty());
    desk.key("down");
    desk.key("enter");
    assert_eq!(desk.reply("new")["result"], json!({"ids":["k1"]}));
    desk.prompt("cancel", many());
    desk.key("escape");
    assert_eq!(desk.reply("cancel")["result"], json!({"cancelled":true}));
    assert!(desk.replies.try_recv().is_err());
}
