//! One disposable workspace per test. Drive the command windows through
//! their actual fields, buttons and keyboard handlers.
use super::*;
use crate::keymap::{CommandBrowser, CommandPage};
use olo_kit::agent::Node;
use olo_rex_client::{KeymapAction, KeymapConfigInfo};

const PANEL: &str = "Shortcut test panel";
const SIDEBAR: &str = "client.sidebar.toggle";

fn browser(group: &str, pages: Vec<CommandPage>) {
    keymap::set_command_browser(CommandBrowser {
        title: PANEL.into(),
        palette: PANEL.into(),
        categories: vec![("Commands".into(), group.into())],
        tools: [("Reload", "reload"), ("Remove", "remove"), ("Run", "run"), ("Save", "save")].into_iter().map(|(label, id)| (label.into(), id.into())).collect(),
        shortcut: "Key sequence".into(),
        arguments: "Parameters".into(),
        pages,
        ..Default::default()
    });
}

fn panel<T: Send + 'static>(read: impl Fn(&mut WindowCx) -> T + Sync + Send + 'static) -> T {
    let read = Arc::new(read);
    let end = Instant::now() + WAIT;
    loop {
        let action = read.clone();
        let mut found = olo_kit::ask_windows_with(WAIT, move |cx, reply| {
            if cx.window_title().as_ref() == PANEL {
                let action = action.clone();
                cx.flush_then(move |cx| {
                    let _ = reply.send(action(cx));
                });
            }
        });
        if let Some(answer) = found.pop() {
            assert!(found.is_empty());
            return answer;
        }
        assert!(Instant::now() < end, "The command panel did not open.");
        std::thread::yield_now();
    }
}

fn wait_for(description: &str, visible: impl Fn(&[Node]) -> bool) {
    let end = Instant::now() + WAIT;
    // The in-memory host has no worker thread. Let its pending Save
    // and Reload tasks run between reads of the command window.
    the_hub().rt.block_on(async {
        loop {
            let nodes = panel(|cx| cx.agent_nodes());
            if visible(&nodes) {
                return;
            }
            assert!(Instant::now() < end, "{description}: {nodes:?}");
            tokio::task::yield_now().await;
        }
    });
}

fn named<'a>(nodes: &'a [Node], role: &str, name: &str) -> Option<&'a Node> {
    nodes.iter().find(|node| node.role == role && node.name.as_ref().is_some_and(|s| s.as_ref() == name))
}

fn click(button: &'static str) {
    let at = panel(move |cx| named(&cx.agent_nodes(), "Button", olo_kit::words::tr(button)).filter(|n| n.enabled).unwrap().bounds.center());
    for down in [true, false] {
        panel(move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
    }
}

fn insert(field: &'static str, text: &'static str) {
    let focused = panel(move |cx| {
        let fields = cx.agent_nodes();
        let i = fields.iter().position(|n| n.role == "TextInput" && n.name.as_ref().is_some_and(|s| s.as_ref() == field)).unwrap();
        cx.focus_agent_node(i)
    });
    assert!(focused);
    panel(move |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(text.into())));
    wait_for(text, |nodes| named(nodes, "TextInput", field).and_then(|n| n.value.as_ref()).is_some_and(|v| v.as_ref() == text));
}

fn key(key: &'static str) {
    panel(move |cx| cx.headless_key(key)).recv_timeout(WAIT).unwrap();
}

#[test]
fn a_folder_setting_opens_its_editor_but_rejects_an_explicit_invalid_argument() {
    const FOLDER: &str = "client.setting.terminal.new_sessions.default_folder";
    let Some(desk) = Desk::open_otalk("key_workflows::a_folder_setting_opens_its_editor_but_rejects_an_explicit_invalid_argument") else { return };
    let before = crate::settings::otalk::current().workspace().default_folder;
    for args in [None, Some(json!({})), Some(json!({"value":false})), Some(json!({"path":"/wrong"}))] {
        assert!(keymap::decode_action(FOLDER, args).is_err());
    }
    assert!(!keymap::action_spec(FOLDER).unwrap().palette);
    assert!(keymap::decode_action(FOLDER, Some(json!({"value":"/work/plans"}))).is_ok());
    browser("all", vec![CommandPage { id: "settings".into(), title: "Settings".into(), groups: vec!["settings".into()], ..Default::default() }]);
    desk.run("client.palette.toggle");
    insert("Filter commands", FOLDER);
    wait_for("the folder editor shortcut", |nodes| named(nodes, "Label", FOLDER).is_some() && named(nodes, "Button", "Open").is_some_and(|n| n.enabled));
    insert("Parameters", r#"{"value":false}"#);
    wait_for("the explicit command", |nodes| named(nodes, "Button", "Run").is_some_and(|n| n.enabled));
    olo_kit::words::set("de");
    assert_eq!(keymap::decode_action(FOLDER, Some(json!({"value":false}))).unwrap_err(), "A text value is required.");
    key("enter");
    wait_for("the folder error in the palette", |nodes| {
        named(nodes, "Label", "Geben Sie einen Textwert ein.").is_some()
            && named(nodes, "TextInput", "Parameters").is_some_and(|n| n.value.as_ref().is_some_and(|s| s.as_str() == r#"{"value":false}"#))
    });
    assert_eq!(crate::settings::otalk::current().workspace().default_folder, before);
}

#[test]
fn desktop_navigation_keeps_the_selected_page_and_escape_discards_only_the_argument() {
    let Some(desk) = Desk::open_otalk("key_workflows::desktop_navigation_keeps_the_selected_page_and_escape_discards_only_the_argument") else { return };
    let pages = (1..=40).map(|n| CommandPage { id: format!("p{n}"), title: format!("Group {n}"), groups: vec![SIDEBAR.into()], ..Default::default() }).collect();
    browser("server", pages);
    let before = desk.shown();
    desk.run("client.palette.toggle");
    let selection = || {
        let nodes = panel(|cx| cx.agent_nodes());
        let selected = nodes.iter().find(|n| n.role == "Row" && n.selected == Some(true)).expect("selected row on screen");
        let title = selected.name.as_ref().unwrap().split_whitespace().take(2).collect::<Vec<_>>();
        assert_eq!(title[0], "Group");
        title[1].parse::<usize>().unwrap()
    };
    assert_eq!(selection(), 1);
    key("pagedown");
    let page = selection();
    assert!(page > 2 && page < 40);
    key("pageup");
    assert_eq!(selection(), 1);
    key("end");
    assert_eq!(selection(), 40);
    key("down");
    assert_eq!(selection(), 40);
    key("home");
    assert_eq!(selection(), 1);
    key("end");
    key("enter");
    wait_for(SIDEBAR, |nodes| named(nodes, "Label", SIDEBAR).is_some());
    insert("Parameters", r#"{"draft":true}"#);
    key("escape");
    wait_for("return to the page filter", |nodes| {
        named(nodes, "TextInput", "Parameters").is_some_and(|n| n.value.as_ref().is_none_or(|v| v.is_empty()))
            && nodes.iter().any(|n| n.role == "TextInput" && n.focused)
            && named(nodes, "Label", SIDEBAR).is_some()
    });
    key("escape");
    assert_eq!(selection(), 40);
    key("escape");
    let end = Instant::now() + WAIT;
    while !olo_kit::ask_windows(WAIT, |cx| (cx.window_title().as_ref() == PANEL).then_some(())).is_empty() {
        assert!(Instant::now() < end, "Escape at the root did not close the palette.");
    }
    assert_eq!(desk.shown(), before);
}

#[test]
fn the_script_gets_each_origin_and_stops_at_the_first_declined_command() {
    const ACTION: &str = "try_mode";
    let Some(desk) = Desk::open_otalk("key_workflows::the_script_gets_each_origin_and_stops_at_the_first_declined_command") else { return };
    desk.grant(true);
    let (control, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests());
    desk.hub.test_action_queue(&control);
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.keymap_config = Some(KeymapConfigInfo { generation: 1, ..Default::default() });
        host.keymap_actions = vec![KeymapAction { name: ACTION.into(), title: Some("Try Mode".into()), kind: Some("lua".into()), ..Default::default() }];
        host.keymap_bindings = vec![olo_rex_client::KeymapBinding { action: ACTION.into(), keys: vec!["f8".into()], source: Some("init.lua".into()), ..Default::default() }];
    }
    handle_hub_notice(HubNotice::StateChanged);
    browser("server", vec![]);
    let before = desk.shown();
    let mut answer = |origin: &str, result: Value| {
        let (request, reply) = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, requests.recv()).await.unwrap().unwrap() });
        assert_eq!(request["method"], "client.action");
        assert_eq!(request["payload"]["action"], ACTION);
        assert_eq!(request["payload"]["origin"], origin);
        reply.send(result).unwrap();
    };
    desk.key("f8");
    answer("key", json!({"result":"key"}));
    desk.run("client.palette.toggle");
    wait_for(ACTION, |nodes| named(nodes, "Label", ACTION).is_some());
    key("enter");
    answer("palette", json!({"result":"palette"}));
    assert_eq!(desk.shown(), before);

    let run = drawn(&desk.window, |cx| cx.update_main_view(|w: &mut RexWindow, cx| w.run_command(ACTION, None, cx)).unwrap());
    // Unknown commands can come from a newer peer. A known command that
    // fails has to stop the remaining work and report the failure.
    answer(
        "api",
        json!({
            "result":"complete",
            "client_actions":[
                {"action":"unrecognized_future_command"},
                {"action":SIDEBAR},
                {"action":"client.mode.enter","args":{"name":"removed"}},
                {"action":SIDEBAR}
            ]
        }),
    );
    let error = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.unwrap().unwrap_err() });
    assert_eq!(error.message, "This key mode no longer exists");
    assert_ne!(desk.shown(), before);
    assert!(app().keymap.active_mode_name().is_none());
    assert!(requests.try_recv().is_err());
}

#[test]
fn a_selected_script_cannot_run_its_same_title_replacement_after_reload() {
    let Some(desk) = Desk::open_otalk("key_workflows::a_selected_script_cannot_run_its_same_title_replacement_after_reload") else { return };
    browser("server", vec![]);
    let publish = |name: &str, generation| {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.keymap_config = Some(KeymapConfigInfo { generation, ..Default::default() });
        host.keymap_actions = vec![KeymapAction { name: name.into(), kind: Some("lua".into()), title: Some("Show account".into()), ..Default::default() }];
        drop(state);
        handle_hub_notice(HubNotice::StateChanged);
    };
    publish("old_account", 1);
    desk.run("client.palette.toggle");
    wait_for("original command", |nodes| named(nodes, "Label", "old_account").is_some());
    publish("other_account", 2);
    assert!(app().keymap.target("old_account").is_none());
    assert_eq!(app().keymap.target("other_account"), Some(keymap::KeyTarget::Server));
    key("enter");
    wait_for("refusal", |nodes| named(nodes, "Label", "That server command is no longer available.").is_some() && named(nodes, "Label", "other_account").is_none());
    key("escape");
}

#[test]
fn offline_edits_leave_the_other_writer_alone_and_reconnect_above_the_script() {
    let Some(desk) = Desk::open_otalk("key_workflows::offline_edits_leave_the_other_writer_alone_and_reconnect_above_the_script") else { return };
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.control = None;
        host.conn_state = HostConnState::Disconnected;
    }
    browser(SIDEBAR, vec![]);
    desk.run("client.shortcuts.edit");
    wait_for("sidebar shortcut", |nodes| named(nodes, "Label", SIDEBAR).is_some());
    insert("Key sequence", "f8");
    click("Save");
    let saved = olo_kit::words::tr("Saved locally. Shortcuts will apply when Rex reconnects.");
    let deferred = olo_kit::words::tr("Shortcuts will apply when Rex reconnects.");
    wait_for("deferred shortcut", |nodes| named(nodes, "Label", saved).is_some());
    let file = crate::alternate::profile().unwrap().join("shortcuts.json");
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
    let mut actual = read();
    assert_eq!(actual["layer"]["bindings"], json!([{"action": SIDEBAR, "keys": ["f8"]}]));
    assert!(keymap::overrides("remote", &[]).is_empty());
    actual["layer"]["bindings"][0]["keys"] = json!(["f9"]);
    std::fs::write(&file, serde_json::to_vec(&actual).unwrap()).unwrap();
    wait_for("a concurrent edit blocks Save", |nodes| {
        named(nodes, "Button", olo_kit::words::tr("Save")).is_some_and(|n| !n.enabled) && named(nodes, "Label", "Shortcuts changed on disk. Reload to use them and discard your draft.").is_some()
    });
    assert_eq!(read(), actual);
    click("Reload");
    wait_for("reload the other writer’s shortcut", |nodes| {
        named(nodes, "TextInput", "Key sequence").and_then(|n| n.value.as_ref()).is_some_and(|s| s.as_ref() == "f9") && named(nodes, "Button", olo_kit::words::tr("Save")).is_some_and(|n| n.enabled)
    });
    let nodes = panel(|cx| cx.agent_nodes());
    assert!(named(&nodes, "Label", saved).is_none(), "Reload incorrectly reported a save.");
    assert!(named(&nodes, "Label", deferred).is_some(), "{nodes:?}");
    if olo_kit::words::current().code == "de" {
        assert_eq!(deferred, "Die Tastenkürzel gelten, sobald Rex wieder verbunden ist.");
        assert_eq!(saved, format!("Lokal gespeichert. {deferred}"));
    }
    panel(|cx| cx.close_window_seen()).recv_timeout(WAIT).unwrap();

    let (ctrl, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(31)));
    let layers = keymap::overrides("local", &[]);
    let (reply, desktop) = desk.hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            let (reply, ()) = tokio::join!(keymap::negotiate(&ctrl, "local", &[], &layers), async {
                let (request, answer) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "client.keymap");
                assert_eq!(request["payload"]["overrides"], json!([actual["layer"]]));
                answer
                    .send(json!({
                        "config": {"path":"init.lua", "generation":3},
                        "modes": [{"name":"script"}],
                        "bindings": [
                            {"action":SIDEBAR, "keys":["f9"], "source":"olo-user"},
                            {"action":"client.mode.enter", "args":{"name":"script"}, "keys":["f9"], "source":"init.lua"}
                        ]
                    }))
                    .unwrap();
            });
            reply.unwrap()
        })
        .await
        .unwrap()
    });
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.control = Some(ctrl);
        host.conn_state = HostConnState::Connected;
        host.desktop_keys = desktop;
        host.keymap_bindings = reply.bindings;
        host.keymap_config = Some(reply.config);
        host.keymap_modes = reply.modes.unwrap();
    }
    handle_hub_notice(HubNotice::StateChanged);
    let shown = desk.shown();
    desk.key("f8");
    assert_eq!(desk.shown(), shown);
    desk.key("f9");
    assert_ne!(desk.shown(), shown);
    assert!(app().keymap.active_mode_name().is_none());
    assert_eq!(read(), actual);
}

fn mac(desk: &Desk, bindings: &[(&str, &str)]) {
    olo_kit_base::keys::set(&olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Mac));
    let rows = bindings
        .iter()
        .map(|(keys, action)| olo_rex_client::KeymapBinding { keys: vec![keys.to_string()], action: action.to_string(), source: Some("olo-workspace".into()), ..Default::default() })
        .collect::<Vec<_>>();
    app().keymap.rebuild(&rows, &[], &[]);
    drawn(&desk.window, |_| ());
}

fn command(desk: &Desk, keys: &'static str) {
    drawn(&desk.window, move |cx| cx.headless_command_key(keys)).recv_timeout(WAIT).unwrap();
    drawn(&desk.window, |_| ());
}

#[test]
fn mac_navigation_switches_sidebar_and_activity_then_leaves_filter_text_alone() {
    let Some(desk) = Desk::open_otalk("key_workflows::mac_navigation_switches_sidebar_and_activity_then_leaves_filter_text_alone") else { return };
    select_copy_test_pane(&desk);
    mac(&desk, &[("cmd+/", SIDEBAR), ("cmd+.", "client.sidebar.activity.toggle"), ("alt+cmd+f", "client.sidebar.filter.focus")]);
    let active = || desk.hub.state.lock().unwrap().settings.sidebar_mode == SidebarMode::Activity;
    assert!(!active());
    let shown = desk.shown();
    command(&desk, "ctrl-/");
    assert_ne!(desk.shown(), shown);
    command(&desk, "ctrl-/");
    assert_eq!(desk.shown(), shown);
    command(&desk, "ctrl-.");
    assert!(active());
    command(&desk, "ctrl-alt-f");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("work".into())));
    let search = || {
        drawn(&desk.window, |cx| {
            cx.update_main_view(|w: &mut RexWindow, cx| {
                let field = w.activity_search_field.as_ref().unwrap();
                (field.is_focused(cx), field.read(cx).text().to_owned())
            })
            .unwrap()
        })
    };
    assert_eq!(search(), (true, "work".into()));
    desk.key("escape");
    assert_eq!(search(), (false, String::new()));
    assert!(active());
    command(&desk, "ctrl-.");
    assert!(!active());
}

#[test]
fn the_terminal_yields_keyboard_focus_to_the_sidebar_and_find() {
    let Some(desk) = Desk::open_otalk("key_workflows::the_terminal_yields_keyboard_focus_to_the_sidebar_and_find") else { return };
    select_copy_test_pane(&desk);
    let keyboard = |role: &'static str| {
        drawn(&desk.window, move |cx| {
            let nodes = cx.agent_nodes();
            assert_eq!(nodes.iter().filter(|n| n.role == "Terminal").count(), 1);
            let receivers: Vec<_> = nodes.iter().filter(|n| n.focused && matches!(n.role, "TextInput" | "Terminal")).map(|n| n.role).collect();
            assert_eq!(receivers, [role]);
        });
    };
    keyboard("Terminal");
    desk.run("pane.view_activity");
    desk.run("client.sidebar.filter.focus");
    desk.key("h->h");
    keyboard("TextInput");
    desk.run("client.sidebar.activity.toggle");
    keyboard("Terminal");
    desk.run("client.find.open");
    keyboard("TextInput");
    desk.key("escape");
    keyboard("Terminal");
}

#[test]
fn mac_find_shortcuts_step_both_directions_without_taking_the_field() {
    let Some(desk) = Desk::open_otalk("key_workflows::mac_find_shortcuts_step_both_directions_without_taking_the_field") else { return };
    let block = select_copy_test_pane(&desk);
    mac(&desk, &[("cmd+f", "client.find.open"), ("cmd+g", "client.find.next"), ("shift+cmd+g", "client.find.previous")]);
    block.lock().unwrap().terminal.vt_write(b"needle first\r\nneedle second\r\nneedle third");
    command(&desk, "ctrl-f");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("needle".into())));
    let check = |index| {
        let wanted = find_said("needle", 3, Some(index), None);
        olo_kit::lint::until_drawn(&desk.window, "focused Find and the requested match", move |_, cx| {
            let nodes = cx.agent_nodes();
            named(&nodes, "Label", &wanted).is_some() && nodes.iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_ref().is_some_and(|s| s.as_ref() == "needle"))
        });
        assert_eq!(block.lock().unwrap().search.selected_index(), Some(index));
    };
    check(0);
    command(&desk, "ctrl-g");
    check(1);
    command(&desk, "ctrl-shift-g");
    check(0);
    desk.key("escape");
    assert_eq!(block.lock().unwrap().search.total_matches(), 0);
}

#[test]
fn a_failed_pane_move_shows_the_same_reason_as_the_interrupted_batch() {
    use automation::{Outcome, Status, submit_until};

    let Some(desk) = Desk::open_otalk("key_workflows::a_failed_pane_move_shows_the_same_reason_as_the_interrupted_batch") else { return };
    select_copy_test_pane(&desk);
    drawn(&desk.window, |_| ());
    let shown = desk.shown();
    let (sent, reply) = tokio::sync::oneshot::channel();
    let intent = serde_json::from_value(json!({
        "intent":"RunRexActionIntent", "action":[SIDEBAR, "pane.move.left", SIDEBAR]
    }))
    .unwrap();
    let _request = submit_until(Instant::now() + WAIT, intent, move |outcome| sent.send(outcome).unwrap()).unwrap();
    let outcome = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, reply).await.unwrap().unwrap().unwrap() });
    let Outcome::Interrupted { completed: 1, results, operation: 2, status: Status::Failed, reason } = outcome else { panic!("Expected a partial move result: {outcome:?}") };
    assert_eq!(reason, "There is no adjacent pane in that direction.");
    assert_ne!(desk.shown(), shown);
    assert_eq!(results, [json!({"shown":desk.shown()})]);

    drawn(&desk.window, |cx| cx.update_main_view(|w: &mut RexWindow, cx| w.execute_action("pane.move.left", None, cx)).unwrap());
    olo_kit::lint::until_drawn(&desk.window, "the command problem and its reason", move |_, cx| {
        let nodes = cx.agent_nodes();
        nodes.iter().any(|n| n.role == "Document" && n.value.as_ref().is_some_and(|value| value.as_ref() == reason.as_str()))
    });
    assert_ne!(desk.shown(), shown);
}

#[test]
fn the_palette_enters_a_named_mode_and_returns_to_the_previous_mode() {
    let Some(desk) = Desk::open_otalk("key_workflows::the_palette_enters_a_named_mode_and_returns_to_the_previous_mode") else { return };
    let modes = [SIDEBAR, "outer"].map(|name| olo_rex_client::KeymapMode { name: name.into(), ..Default::default() });
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.keymap_config = Some(KeymapConfigInfo { generation: 1, ..Default::default() });
        host.keymap_modes = modes.into();
    }
    handle_hub_notice(HubNotice::StateChanged);
    app().keymap.enter_mode("outer".into(), false);
    let shown = desk.shown();
    browser("client.mode.exit", vec![CommandPage { id: "modes".into(), title: "Keyboard Modes".into(), groups: vec!["modes".into()], ..Default::default() }]);

    let select_modes = || {
        desk.run("client.palette.toggle");
        wait_for("mode page", |nodes| named(nodes, "Label", "Keyboard Modes").is_some());
        key("enter");
    };
    let closed_in_mode = |mode: &str| {
        let end = Instant::now() + WAIT;
        loop {
            let closed = olo_kit::ask_windows(WAIT, |cx| (cx.window_title().as_ref() == PANEL).then_some(())).is_empty();
            if closed && app().keymap.active_mode_name() == Some(mode) {
                break;
            }
            assert!(Instant::now() < end, "The palette did not return to the workspace in mode {mode}.");
            std::thread::yield_now();
        }
        assert_eq!(desk.shown(), shown);
    };
    let current = |mode: &str| {
        wait_for("the selected row is the active mode", |nodes| {
            nodes.iter().any(|node| node.role == "Row" && node.selected == Some(true) && node.name.as_ref().is_some_and(|name| name.starts_with(mode) && name.contains(olo_kit::words::tr("Current"))))
        });
    };
    select_modes();
    current("outer");
    olo_kit::words::set("de");
    key("home");
    wait_for("mode named after a command", |nodes| named(nodes, "Label", SIDEBAR).is_some() && named(nodes, "Button", "Aktivieren").is_some_and(|n| n.enabled));
    olo_kit::words::set("en");
    key("enter");
    closed_in_mode(SIDEBAR);
    select_modes();
    current(SIDEBAR);
    key("escape");
    key("end");
    wait_for("leave mode", |nodes| named(nodes, "Label", "client.mode.exit").is_some());
    key("enter");
    closed_in_mode("outer");
}

#[test]
fn a_held_position_owns_its_release_when_the_logical_letter_changes() {
    use olo_kit::{KeyDownEvent, Keystroke};
    let binding = |key: &str, action: &str| olo_rex_client::KeymapBinding { keys: vec![key.into()], action: action.into(), ..Default::default() };
    let rows = [binding("ctrl+[KeyQ]", "client.scroll.page_up"), binding("ctrl+a", "client.scroll.page_down")];
    let mut map = KeymapEngine::new(&rows, &[], &[]);
    let event = |key, is_held| KeyDownEvent { keystroke: Keystroke::parse(key).unwrap(), is_held };
    let press = |map: &mut KeymapEngine, event: &KeyDownEvent, code| map.handle_event(event, false, Some(code), Some("terminal"), |_, _| true);
    let a = event("ctrl-a", false);
    let q = event("ctrl-q", true);
    assert!(matches!(press(&mut map, &a, 16), KeyMatch::Execute { action, .. } if action == "client.scroll.page_up"));
    assert!(!map.release(&a.keystroke, Some(30)));
    assert!(matches!(press(&mut map, &q, 16), KeyMatch::Execute { action, .. } if action == "client.scroll.page_up"));
    map.rebuild(&rows[1..], &[], &[]);
    assert!(matches!(press(&mut map, &q, 16), KeyMatch::Blocked));
    assert!(map.release(&q.keystroke, Some(16)));
    assert!(!map.release(&q.keystroke, Some(16)));
    assert!(matches!(press(&mut map, &a, 30), KeyMatch::Execute { action, .. } if action == "client.scroll.page_down"));
    assert!(map.release(&a.keystroke, Some(30)));
}
