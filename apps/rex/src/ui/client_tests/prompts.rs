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
fn command_approval_translates_the_request_and_count_but_keeps_the_host_and_command() {
    use crate::bridge_run::{RunApprovals, RunPrompt};
    use olo_kit::{Cx, ScrollHandle, lint, words};

    struct Review(RunPrompt, ScrollHandle);
    impl View for Review {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            panels::render_run_approve_panel(Some(self.0.clone()), &self.1, |_, _| panic!("the test never answers the request"))
        }
    }

    if !isolated_in(std::thread::current().name().unwrap(), false, Some("de")) {
        return;
    }
    let _lint = Lint::new();
    words::set("de");
    let approvals = RunApprovals::new(|| {}, || {});
    approvals.show_demo("1");
    let mut prompt = approvals.current().unwrap();
    prompt.host = "Open 画面 {}".into();
    prompt.command = "printf '%s' 'Open {}'".into();
    prompt.queued = 2;
    let options = WindowOptions::alert("Run Command", panels::RUN_APPROVE_WIDTH, 120.);
    let window = olo_kit::open_window(options, move |_| Review(prompt, ScrollHandle::new()));
    lint::settle(&window);
    let nodes = lint::nodes(&window);
    window.close();
    let shown = |role: &str| nodes.iter().filter(|n| !n.offscreen && n.role == role).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>();
    assert_eq!(shown("Button"), ["Ablehnen", "Erlauben"]);
    let labels = shown("Label");
    for text in [
        "Befehl auf diesem Computer ausführen",
        "Eine Sitzung auf Open 画面 {} möchte diesen Befehl ausführen.",
        "printf '%s' 'Open {}'",
        "1 weiterer Befehl wartet.",
        "Sie können den Befehl auch mit Touch ID genehmigen.",
    ] {
        assert!(labels.contains(&text), "missing {text:?} in {labels:?}");
    }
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
fn a_terminal_claims_its_size_only_after_the_prompt_closes() {
    let Some(desk) = Desk::open("prompts::a_terminal_claims_its_size_only_after_the_prompt_closes") else { return };
    desk.grant(true);
    let view = serde_json::from_value(json!({
        "session_id":"s","revision":1,"active_window_id":"w",
        "windows":[{"window_id":"w","focused_block_id":"b","layers":[
            {"kind":"tiled","layer_id":"tile","blocks":[{"block_id":"b"}]}
        ]}]
    }))
    .unwrap();
    let block = Arc::new(Mutex::new(crate::hub::BlockRuntime::new(40, 12, &TerminalTheme::default())));
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Session".into() });
        host.sessions.insert("s".into(), view);
        state.blocks.insert(BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() }, block.clone());
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|w: &mut RexWindow, cx| w.message(WinMsg::SelectSession("local".into(), "s".into()), cx)).unwrap();
        cx.headless_active(false);
    });
    desk.prompt("size", many());
    assert!(!visible(&desk).is_empty());
    let mut claims = desk.hub.test_size_claims("local");
    block.lock().unwrap().other_size_owner = true;
    for scale in [1., 1.5, 2.] {
        drawn(&desk.window, move |cx| {
            cx.headless_active(true);
            cx.set_headless_scale(scale);
            cx.resize_window(olo_kit::size(px(740. + scale * 20.), px(420.)));
        });
        olo_kit::lint::until_drawn(&desk.window, "the prompt at its new scale", move |w: &mut RexWindow, cx| {
            w.window_active && w.overlay.is_some() && !cx.resize_pending() && cx.scale_factor() == scale
        });
        assert!(claims().is_empty(), "a hidden terminal claimed its size at {scale}x");
    }
    desk.key("escape");
    drawn(&desk.window, |cx| {
        assert!(cx.agent_nodes().iter().any(|n| n.role == "Terminal"));
    });
    assert_eq!(claims(), [("s".to_owned(), vec!["b".to_owned()])], "the visible terminal kept another client's size");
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
