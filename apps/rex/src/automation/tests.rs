use super::*;

fn inventory_fixture() -> Inventory {
    let mut inventory = Inventory { name: "Olo Rex Client", version: "1", frontmost: true, hosts: Vec::new(), sessions: Vec::new(), current: None, actions: Vec::new() };
    for name in ["local", "build"] {
        let remote = name != "local";
        inventory.hosts.push(Host { id: name.into(), name: name.into(), connected: true, remote });
        inventory.sessions.push(Session { id: "session:1".into(), name: "Work".into(), host: name.into(), host_name: name.into(), remote, window_id: None });
    }
    for (id, title) in [("client.sidebar.toggle", "Toggle Sidebar"), ("layout", "Workspace"), ("other_layout", "Workspace")] {
        inventory.actions.push(Action { id: id.into(), title: title.into(), category: String::new(), summary: String::new() });
    }
    inventory
}

#[test]
fn duplicate_session_ids_need_a_host_and_a_duplicate_title_needs_an_action_id() {
    let data = inventory_fixture();
    assert!(data.session(&SessionRef::Text("session:1".into())).is_err());
    assert!(data.session(&SessionRef::Text("Work".into())).is_err());
    let intent: Intent = serde_json::from_value(json!({"intent":"OpenRexSessionIntent","session":{"id":"session:1","host":"build"}})).unwrap();
    let Intent::OpenRexSessionIntent { session } = intent else { unreachable!() };
    assert_eq!(data.session(&session.items()[0]).unwrap().host, "build");
    assert!(data.action(ActionRef::Text("Workspace".into())).is_err());
    assert_eq!(data.action(ActionRef::Text("layout".into())).unwrap().0, "layout");
    assert_eq!(data.action(ActionRef::Text("Toggle Sidebar".into())).unwrap().0, "client.sidebar.toggle");
    assert_eq!(data.action(ActionRef::Text("app.toggle_sidebar".into())).unwrap().0, "app.toggle_sidebar");
    assert!(data.action(ActionRef::Text("olo.clipboard.get".into())).is_err());
}

#[tokio::test]
async fn a_remote_folder_never_expands_on_the_desktop() {
    assert!(explicit_folder("~/code".into(), true).await.is_err());
    assert!(explicit_folder("relative".into(), true).await.is_err());
    assert_eq!(explicit_folder("/data/build one".into(), true).await.unwrap(), "/data/build one");
    assert!(serde_json::from_value::<Intent>(json!({"intent":"OpenFoldersInRexIntent","folders":["/tmp"],"host":"build"})).is_err());
}

#[test]
fn returned_sessions_and_actions_round_trip_without_falling_back_to_similar_names() {
    let mut inventory = inventory_fixture();
    let remote: SessionRef = serde_json::from_value(serde_json::to_value(&inventory.sessions[1]).unwrap()).unwrap();
    let exact: ActionRef = serde_json::from_value(serde_json::to_value(&inventory.actions[1]).unwrap()).unwrap();
    assert_eq!(inventory.session(&remote).unwrap().host, "build");
    assert_eq!(inventory.action(exact.clone()).unwrap().0, "layout");
    inventory.sessions[1].id = "new".into();
    inventory.sessions[1].name = "session:1".into();
    inventory.actions[1].id = "new".into();
    inventory.actions[1].title = "layout".into();
    assert!(inventory.session(&remote).is_err());
    assert!(inventory.action(exact).is_err());
    assert!(inventory.action(ActionRef::Named { id: "new".into(), args: Some(json!("bad")) }).is_err());
    assert_eq!(inventory.action(ActionRef::Text("layout".into())).unwrap().0, "new");
}

#[test]
fn a_remote_host_named_local_cannot_be_the_destination_for_desktop_folders() {
    let mut inventory = inventory_fixture();
    inventory.hosts.remove(0);
    inventory.hosts[0].name = "local".into();
    assert!(inventory.host("local").unwrap().remote);
    assert!(inventory.local().is_err());
}

fn request(desk: &crate::ui::client_tests::Desk, request: Value) -> Result<Outcome, String> {
    let (done, reply) = tokio::sync::oneshot::channel();
    submit(serde_json::from_value(request).unwrap(), move |result| {
        let _ = done.send(result);
    })?;
    desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(8), reply).await.unwrap().unwrap() })
}

#[test]
fn automation_steps_the_focused_find_field_without_enabling_terminal_input() {
    use olo_kit::lint::drawn;
    let Some(desk) = client_tests::Desk::open_otalk("ui::automation::tests::automation_steps_the_focused_find_field_without_enabling_terminal_input") else { return };
    let block = client_tests::select_copy_test_pane(&desk);
    drawn(&desk.window, |_| ());
    {
        let mut b = block.lock().unwrap();
        b.terminal.vt_write(b"jade north\r\n");
        b.terminal.vt_write(&b"sample\r\n".repeat(320));
        b.terminal.vt_write(b"jade south\r\nready");
    }
    let run = |action: Value| request(&desk, json!({"intent":"RunRexActionIntent","action":action}));
    run(json!("client.find.open")).unwrap();
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("jade".into())));
    let hit = |index| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !drawn(&desk.window, move |cx| {
            let label = find_said("jade", 2, Some(index), None);
            let nodes = cx.agent_nodes();
            nodes.iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_ref() == label))
                && nodes.iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_ref().is_some_and(|s| s.as_ref() == "jade"))
        }) {
            assert!(Instant::now() < deadline, "No Find result at index {index}");
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = block.lock().unwrap();
        assert_eq!(b.search.selected_index(), Some(index));
        let current = b.search.viewport_matches(&b.terminal).into_iter().find(|hit| hit.selected).unwrap();
        assert_eq!(b.terminal.viewport_row_text(current.start_row).trim_end(), ["jade south", "jade north"][index]);
    };
    hit(0);
    for action in [json!({"id":"pane.send_key","args":{"key":"x"}}), json!("pane.paste"), json!("client.scroll.bottom")] {
        assert_eq!(run(action).unwrap_err(), "That Rex command is unavailable for this selection.");
    }
    run(json!("client.find.next")).unwrap();
    hit(1);
    run(json!("client.find.previous")).unwrap();
    hit(0);
}

#[test]
fn a_single_copy_pane_id_intent_returns_the_bare_id_or_the_display_refusal() {
    use olo_kit::{clipboard, lint::drawn};
    let name = "ui::automation::tests::a_single_copy_pane_id_intent_returns_the_bare_id_or_the_display_refusal";
    let Some(desk) = client_tests::Desk::open_otalk(name) else { return };
    client_tests::select_copy_test_pane(&desk);
    drawn(&desk.window, |_| ());
    let id = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.focused_block_key().unwrap().block_id).unwrap());
    let copy = || request(&desk, json!({"intent":"RunRexActionIntent","action":"pane.copy_id"}));
    let Outcome::Actions { results } = copy().unwrap() else { panic!("expected one result") };
    assert_eq!(results, [json!(id)]);
    let (sent, pasted) = std::sync::mpsc::channel();
    clipboard::paste_item(move |item| sent.send(item.and_then(|i| i.text())).unwrap());
    assert_eq!(pasted.recv_timeout(Duration::from_secs(5)).unwrap(), Some(id));
    clipboard::headless_refuse(true);
    let refusal = copy();
    clipboard::headless_refuse(false);
    assert_eq!(refusal.unwrap_err(), "The display did not accept the copy.");
}

#[test]
fn an_action_batch_waits_for_each_real_sidebar_change_and_stops_at_the_first_failure() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::automation::tests::an_action_batch_waits_for_each_real_sidebar_change_and_stops_at_the_first_failure") else { return };
    let shown = || olo_kit::lint::drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, _| !view.side_pane.collapsed()).unwrap());
    let before = shown();
    let action = inventory().unwrap().actions.into_iter().find(|a| a.id == "client.sidebar.toggle").unwrap();
    let result = request(&desk, json!({"intent":"RunRexActionIntent","action":[action, "app.toggle_sidebar", "Toggle Sidebar"]})).unwrap();
    let Outcome::Actions { results } = result else { panic!("expected command results") };
    assert_eq!(results, [json!({"shown":!before}), json!({"shown":before}), json!({"shown":!before})]);
    assert_ne!(shown(), before);
    assert!(request(&desk, json!({"intent":"RunRexActionIntent","action":["client.sidebar.toggle", "not.a.real.action", "app.toggle_sidebar"]})).is_err());
    assert_eq!(shown(), before);
}

#[test]
fn the_palette_waits_for_focus_and_refuses_a_replaced_file_connection() {
    use olo_kit::lint::{drawn, until_drawn};
    let name = "ui::automation::tests::the_palette_waits_for_focus_and_refuses_a_replaced_file_connection";
    let Some(desk) = client_tests::Desk::open_otalk(name) else { return };
    let _block = client_tests::select_copy_test_pane(&desk);
    drawn(&desk.window, |cx| cx.headless_active(true));
    until_drawn(&desk.window, "Studio to gain focus", |view: &mut RexWindow, cx| view.window_active && cx.is_window_active());
    let id = drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, _| view.id).unwrap());
    let target = CommandTarget::capture(id).unwrap();
    drawn(&desk.window, |cx| cx.headless_active(false));
    until_drawn(&desk.window, "the palette to take focus", |view: &mut RexWindow, cx| !view.window_active && !cx.is_window_active());
    let before = drawn(&desk.window, |cx| cx.asked_forward());
    target.run("pane.insert_path".into(), None);
    until_drawn(&desk.window, "the workspace activation request", move |_, cx| cx.asked_forward() != before);
    let (replacement, _peer) = desk.hub.rt.block_on(desk.hub.test_requests());
    desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(replacement);
    drawn(&desk.window, |cx| cx.headless_active(true));
    until_drawn(&desk.window, "the pending file command to finish", |view, _| view.window_active && view.problem.is_some());
    let reason = drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.problem.as_ref().unwrap().1.as_ref().unwrap().0.read(cx).text().to_owned()).unwrap());
    assert_eq!(reason, "The workspace changed. Choose the command again.");
}

#[test]
fn opening_one_of_two_equal_session_names_is_visible_to_the_next_intent() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::automation::tests::opening_one_of_two_equal_session_names_is_visible_to_the_next_intent") else { return };
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        for id in ["earlier", "chosen"] {
            host.session_summaries.push(olo_rex_client::SessionSummary { session_id: id.into(), label: "Work".into() });
            host.sessions.insert(id.into(), SessionView { session_id: id.into(), label: "Work".into(), ..Default::default() });
        }
    }
    assert!(request(&desk, json!({"intent":"OpenRexSessionIntent","session":"Work"})).is_err());
    let Outcome::Sessions { sessions } = request(&desk, json!({"intent":"GetRexSessionsIntent"})).unwrap() else { panic!("expected sessions") };
    assert_eq!(sessions.len(), 2);
    let chosen = sessions.iter().find(|s| s.id == "chosen").unwrap();
    let Outcome::Session { session } = request(&desk, json!({"intent":"OpenRexSessionIntent","session":[chosen, "earlier"]})).unwrap() else { panic!("expected one session") };
    assert_eq!(session.id, "chosen");
    let Outcome::Sessions { sessions } = request(&desk, json!({"intent":"GetRexSessionsIntent", "onlyCurrent":true})).unwrap() else { panic!("expected current session") };
    assert_eq!(sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["chosen"]);
    let selected = olo_kit::lint::drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.active_session.clone()).unwrap());
    assert_eq!(selected.as_deref(), Some("chosen"));
}

#[test]
fn history_skips_a_closed_tab_and_confirms_the_displayed_destination() {
    use olo_kit::lint::drawn;
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::automation::tests::history_skips_a_closed_tab_and_confirms_the_displayed_destination") else { return };
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Work".into() });
        let windows = ["a", "c"].into_iter().map(|id| olo_rex_client::WindowView { window_id: id.into(), ..Default::default() }).collect();
        host.sessions.insert("s".into(), SessionView { session_id: "s".into(), windows, active_window_id: Some("c".into()), ..Default::default() });
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|view: &mut RexWindow, cx| {
            view.message(WinMsg::SelectSession("local".into(), "s".into()), cx);
            view.went = crate::went::Went::default();
            for id in ["a", "closed", "c"] {
                view.went.shows(Place::Tab { host: "local".into(), session: "s".into(), window: id.into(), pane: None }, Some(id));
            }
        })
        .unwrap()
    });
    let navigate = |by| {
        let run = drawn(&desk.window, move |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.visit_history(by, cx)).unwrap());
        desk.hub.rt.block_on(run.finish()).map_err(|e| e.message)
    };
    assert_eq!(navigate(-1).unwrap(), json!({"host":"local","session_id":"s","window_id":"a"}));
    assert!(navigate(-1).is_err());
    assert_eq!(inventory().unwrap().current.unwrap().window_id.as_deref(), Some("a"));
    assert_eq!(navigate(1).unwrap(), json!({"host":"local","session_id":"s","window_id":"c"}));
    assert_eq!(inventory().unwrap().current.unwrap().window_id.as_deref(), Some("c"));
    assert!(navigate(1).is_err());
}

#[test]
fn one_workspace_uses_the_selected_hosts_actions_when_switching_revisions() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::automation::tests::one_workspace_uses_the_selected_hosts_actions_when_switching_revisions") else { return };
    for revision in [19, 20, 22, 31] {
        let (control, _requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(revision)));
        let name = format!("host{revision}");
        let tab = olo_rex_client::WindowView { window_id: "tab".into(), ..Default::default() };
        let session = SessionView { session_id: "s".into(), windows: vec![tab], active_window_id: Some("tab".into()), ..Default::default() };
        let mut host = crate::hub::HostRuntime::test_connected(&name, HashMap::from([("s".into(), session)]));
        host.control = Some(control);
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Work".into() });
        desk.hub.state.lock().unwrap().hosts.insert(name, host);
    }
    for revision in [31, 19, 20, 22, 31] {
        let host = format!("host{revision}");
        request(&desk, json!({"intent":"OpenRexSessionIntent","session":{"host":host,"id":"s"}})).unwrap();
        let menu = inventory().unwrap();
        assert_eq!(menu.current.unwrap().host, host);
        let offers = |id: &str| menu.actions.iter().any(|a| a.id == id);
        assert_eq!(offers("session.undo_close"), revision >= 20);
        assert_eq!(offers("client.tab.move_to_next_session"), revision >= 22);
        assert_eq!(offers("client.tab.move_to_previous_session"), revision >= 22);
        assert!(offers("client.sidebar.toggle"));
    }
}

#[test]
fn pane_history_restores_focus_inside_a_tab_and_skips_missing_or_moved_panes() {
    use olo_kit::lint::drawn;
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::automation::tests::pane_history_restores_focus_inside_a_tab_and_skips_missing_or_moved_panes") else { return };
    let profile = crate::test_dir::new("rex-pane-history-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let session: SessionView = serde_json::from_value(json!({
        "revision":1, "session_id":"s", "active_window_id":"t",
        "windows":[
            {"window_id":"t", "focused_block_id":"right", "layers":[
                {"layer_id":"grid","kind":"tiled","blocks":[{"block_id":"right"},{"block_id":"left"}],
                 "layout":{"split":{"split_id":"line","direction":"horizontal","ratio":0.5,
                           "before":{"block_id":"left"},"after":{"block_id":"right"}}}}
            ]},
            {"window_id":"other","layers":[{"layer_id":"m","kind":"tiled","blocks":[{"block_id":"moved"}]}]}
        ]
    }))
    .unwrap();
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "s".into(), label: "Work".into() });
        host.sessions.insert("s".into(), session);
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|view: &mut RexWindow, cx| {
            view.message(WinMsg::SelectSession("local".into(), "s".into()), cx);
            view.went = crate::went::Went::default();
            for pane in ["left", "gone", "moved", "right"] {
                view.went.shows(Place::Tab { host: "local".into(), session: "s".into(), window: "t".into(), pane: Some(pane.into()) }, Some("t"));
            }
            view.went = crate::went::Went::restored(serde_json::from_value(json!(view.went.saved())).unwrap());
        })
        .unwrap()
    });
    let navigate = |by| {
        let run = drawn(&desk.window, move |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.visit_history(by, cx)).unwrap());
        desk.hub.rt.block_on(run.finish()).map_err(|e| e.message)
    };
    assert_eq!(navigate(-1).unwrap(), json!({"host":"local","session_id":"s","window_id":"t","block_id":"left"}));
    assert!(navigate(-1).is_err());
    assert_eq!(navigate(1).unwrap(), json!({"host":"local","session_id":"s","window_id":"t","block_id":"right"}));
    let pin = Source::capture(&desk.hub.state.lock().unwrap(), "local").unwrap();
    assert!(!desk.hub.select_if_current("local", "s", "t", Some("moved"), Some(&pin)));
    let live = desk.hub.state.lock().unwrap();
    assert_eq!(selected_block(&live.hosts["local"].sessions["s"]), Some("right"));
}

#[test]
fn restoring_tab_only_history_learns_the_focused_pane_without_losing_forward() {
    let saved = json!({"places":[
        {"Tab":{"host":"local","session":"s","window":"a"}},
        {"Tab":{"host":"local","session":"s","window":"b"}}
    ],"at":0});
    let mut went = crate::went::Went::restored(serde_json::from_value(saved).unwrap());
    let here = Place::Tab { host: "local".into(), session: "s".into(), window: "a".into(), pane: Some("left".into()) };
    went.shows(here.clone(), Some("a"));
    assert!(matches!(went.step(1, |_| true), Some(Place::Tab { window, pane:None, .. }) if window == "b"));
    assert_eq!(went.step(-1, |_| true), Some(here));
}
