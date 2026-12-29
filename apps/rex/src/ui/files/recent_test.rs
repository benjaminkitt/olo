use super::*;
use crate::settings::otalk;
use crate::ui::client_tests::{Desk, select_copy_test_pane};
use olo_rex_client::ControlClient;

const WAIT: Duration = Duration::from_secs(5);

// Keep the looper check inside the same short guard as the fixture server.
fn drawn<V: View, T: Send + 'static>(window: &WindowHandle<V>, read: impl FnOnce(&mut WindowCx) -> T + Send + 'static) -> T {
    let (send, receive) = std::sync::mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let _ = send.send(read(cx));
        })
    });
    receive.recv_timeout(WAIT).expect("the window did not draw")
}

fn attach(desk: &Desk, control: &ControlClient) {
    // The fixture already owns this terminal. Publish that fact before
    // the window sees the control and asks the server to claim the pane.
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("work").unwrap();
        let block = &mut host.sessions.get_mut("S").unwrap().windows[0].layers[0].blocks[0];
        block.owner = Some(control.client_id().unwrap().to_owned());
    }
    desk.hub.test_action_queue_on("work", control);
}

fn activate(desk: &Desk) {
    // The display thread posts activation to the window. Finish its draw
    // and initial resize on the original connection before attaching the
    // one that checks the picker's requests.
    let queued = drawn(&desk.window, |cx| {
        cx.headless_active(true);
        cx.headless_activations()
    });
    queued.recv_timeout(WAIT).expect("the display did not queue activation");
    drawn(&desk.window, |cx| {
        assert_eq!(cx.update_main_view(|v: &mut RexWindow, cx| v.window_active && cx.is_window_active()), Some(true));
    });
}

fn insert_path(desk: &Desk) -> ProviderRun {
    match drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command("pane.insert_path", None, cx)).unwrap()) {
        run @ ProviderRun::Pending(_) => run,
        ProviderRun::Ready(Err(error)) => panic!("Insert Path failed before opening the picker. {}", error.message),
        _ => panic!("Insert Path did not wait for a choice"),
    }
}

async fn loaded() -> WindowHandle<PathPicker> {
    // The server runs on this thread. Let it answer list_dir between frames.
    let end = Instant::now() + WAIT;
    loop {
        let mut windows = olo_kit::ask_windows(WAIT, |cx| cx.update_main_view(|v: &mut PathPicker, cx| (v.answer.is_some() && v.directory.is_some()).then(|| cx.view_handle())).flatten());
        if let Some(picker) = windows.pop() {
            assert!(windows.is_empty());
            return picker;
        }
        assert!(Instant::now() < end, "no loaded Insert Path picker");
        tokio::task::yield_now().await;
    }
}

fn select(picker: &WindowHandle<PathPicker>, row: usize, expected: Vec<String>) {
    let at = drawn(picker, move |cx| {
        let rows: Vec<_> = cx.agent_nodes().into_iter().filter(|n| n.role == "Row").collect();
        assert_eq!(rows.iter().map(|n| n.name.as_ref().unwrap().to_string()).collect::<Vec<_>>(), expected);
        rows[row].bounds.center()
    });
    for down in [true, false] {
        drawn(picker, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
    }
    let selected = drawn(picker, |cx| cx.update_main_view(|v: &mut PathPicker, _| v.list.selected_row()).unwrap());
    assert_eq!(selected, Some(row));
}

async fn choose_first(file: &'static str, show_saved: bool) {
    let picker = loaded().await;
    let mut expected = Vec::new();
    if show_saved {
        expected.push(format!("/site/Saved plan  {}", olo_kit::words::tr("Recent file")));
    }
    expected.push(format!("{file}  {}", olo_kit::words::tr("File")));
    select(&picker, usize::from(show_saved), expected);
    drawn(&picker, |cx| cx.headless_key("enter")).recv_timeout(WAIT).unwrap();
}

#[test]
fn insert_path_without_an_account_neither_shows_nor_saves_recent_files() {
    let Some(desk) = Desk::open_otalk("ui::files::recent_test::insert_path_without_an_account_neither_shows_nor_saves_recent_files") else { return };
    otalk::update(|m| m.apply("client.setting.terminal.path_browser.recent_paths", &json!({"value":true}))).unwrap();
    let history = crate::alternate::profile().unwrap().join("recent-directories.json");
    assert!(!history.exists());
    let terminal = select_copy_test_pane(&desk);
    {
        let mut b = terminal.lock().unwrap();
        b.input_ready = true;
        b.data_connected = true;
    }
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("work").unwrap();
        host.sessions.get_mut("S").unwrap().windows[0].layers[0].blocks[0].host_id = "same-machine".into();
    }
    for (account, file, show_saved) in
        [(None, "First plan", false), (Some("ann"), "Saved plan", false), (None, "Private plan", false), (Some(""), "Other plan", false), (Some("ann"), "Last plan", true)]
    {
        let before = std::fs::read(&history).ok();
        assert!(otalk::current().recent_paths());
        activate(&desk);
        desk.hub.rt.block_on(async {
            tokio::time::timeout(WAIT, async {
                let (ctrl, mut peer) = desk.hub.test_requests_at(Some(31)).await;
                let identity = async {
                    let (req, send) = peer.recv().await.unwrap();
                    assert_eq!(req["method"], "server.whoami");
                    let mut who = json!({"principal":{"kind":"local","transport":"unix","display":"Private"}});
                    if let Some(account) = account {
                        who["account"] = json!(account);
                    }
                    send.send(who).unwrap();
                };
                let (id, _) = tokio::join!(ctrl.server_whoami(), identity);
                assert_eq!(id.unwrap().payload.account.as_deref(), account);
                assert_eq!(ctrl.capabilities().account().as_deref(), account);
                attach(&desk, &ctrl);
                let run = insert_path(&desk);
                let server = async {
                    let write = format!("'/site/{file}' ");
                    for (name, args, result) in [
                        ("list_dir", json!({"path":"","files":true}), json!({"status":"ok","path":"/site","entries":[{"name":file,"file":true}]})),
                        ("list_dir", json!({"path":"/site","files":true,"prefix":file}), json!({"status":"ok","path":"/site","entries":[{"name":file,"file":true}]})),
                        ("process", Value::Null, json!({})),
                        ("write", json!({"data":write}), json!({})),
                    ] {
                        let (req, send) = peer.recv().await.unwrap();
                        assert_eq!(req["method"], format!("com.superlogical.terminal.{name}"));
                        let payload = &req["payload"];
                        assert_eq!(payload["session_id"], "S");
                        assert_eq!(payload["block_id"], "B");
                        assert_eq!(payload["args"], args);
                        send.send(result).unwrap();
                    }
                };
                let (_, _, result) = tokio::join!(server, choose_first(file, show_saved), run.finish());
                assert_eq!(result.unwrap_or_else(|e| panic!("{}", e.message)), Value::Null);
                assert!(peer.try_recv().is_err());
            })
            .await
            .unwrap();
        });
        if account == Some("ann") {
            let rows: Vec<Value> = serde_json::from_slice(&std::fs::read(&history).unwrap()).unwrap();
            assert_eq!(rows.len(), if show_saved { 2 } else { 1 });
            assert_eq!(rows[0]["path"], format!("/site/{file}"));
            assert!(rows.iter().all(|row| row["scope"] == json!({"host":"work","machine":"same-machine","account":"ann"})));
        } else {
            assert_eq!(std::fs::read(&history).ok(), before);
        }
    }
}

fn open_saved(name: &str) -> Option<(Desk, WindowHandle<PathPicker>, ProviderRun)> {
    let test = format!("ui::files::recent_test::{name}");
    let desk = Desk::open_otalk(&test)?;
    otalk::update(|m| m.apply("client.setting.terminal.path_browser.recent_paths", &json!({"value":true}))).unwrap();
    let history = crate::alternate::profile().unwrap().join("recent-directories.json");
    // This is the legacy folder format. The file's modification time dates the entry.
    olo_kit::store::write_private(&history, br#"[["work","machine:ann","/site/Saved plan"]]"#).unwrap();
    let terminal = select_copy_test_pane(&desk);
    {
        let mut b = terminal.lock().unwrap();
        b.input_ready = true;
        b.data_connected = true;
    }
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("work").unwrap();
        host.sessions.get_mut("S").unwrap().windows[0].layers[0].blocks[0].host_id = "machine".into();
    }
    activate(&desk);
    let (picker, run) = desk.hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            let (ctrl, mut peer) = desk.hub.test_requests_at(Some(31)).await;
            let identity = async {
                let (req, send) = peer.recv().await.unwrap();
                assert_eq!(req["method"], "server.whoami");
                send.send(json!({"principal":{"kind":"local","transport":"unix","display":"Private"},"account":"ann"})).unwrap();
            };
            let (id, _) = tokio::join!(ctrl.server_whoami(), identity);
            id.unwrap();
            attach(&desk, &ctrl);
            let run = insert_path(&desk);
            let (req, send) = peer.recv().await.unwrap();
            assert_eq!(req["method"], "com.superlogical.terminal.list_dir");
            assert_eq!(req["payload"], json!({"session_id":"S","block_id":"B","args":{"path":"","files":true}}));
            send.send(json!({"status":"ok","path":"/site","entries":[{"name":"Sample","file":true}]})).unwrap();
            (loaded().await, run)
        })
        .await
        .unwrap()
    });
    select(&picker, 0, saved_first());
    Some((desk, picker, run))
}

fn saved_first() -> Vec<String> {
    vec![format!("/site/Saved plan  {}", olo_kit::words::tr("Recent folder")), format!("Sample  {}", olo_kit::words::tr("File"))]
}

#[test]
fn hiding_leading_recent_rows_keeps_the_selected_file() {
    let Some((desk, picker, _run)) = open_saved("hiding_leading_recent_rows_keeps_the_selected_file") else { return };
    select(&picker, 1, saved_first());
    let setting =
        drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.run_command("client.setting.terminal.path_browser.recent_paths", Some(json!({"value":false})), cx)).unwrap());
    desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, setting.finish()).await.unwrap().unwrap_or_else(|e| panic!("{}", e.message)) });
    let kept = drawn(&picker, |cx| {
        cx.update_main_view(|v: &mut PathPicker, _| {
            let i = v.list.selected_row()?;
            Some((i, v.list.state().cursor(), v.visible.get(i)?.name.clone()))
        })
        .unwrap()
    });
    assert_eq!(kept, Some((0, Some(0), "Sample".into())));
}

#[test]
fn insert_path_return_waits_for_a_choice_when_two_names_match() {
    let Some((_desk, picker, _run)) = open_saved("insert_path_return_waits_for_a_choice_when_two_names_match") else { return };
    drawn(&picker, |cx| {
        let field = cx.agent_nodes().iter().position(|n| n.role == "TextInput").unwrap();
        assert!(cx.focus_agent_node(field));
    });
    drawn(&picker, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("Sa".into())));
    let end = Instant::now() + WAIT;
    while !drawn(&picker, |cx| cx.update_main_view(|v: &mut PathPicker, _| v.prefix == "Sa").unwrap()) {
        assert!(Instant::now() < end, "the prefix was not applied");
        std::thread::yield_now();
    }
    let waiting = drawn(&picker, |cx| {
        assert!(cx.agent_nodes().iter().any(|n| n.role == "Button" && !n.enabled && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr("Insert"))));
        cx.update_main_view(|v: &mut PathPicker, cx| {
            assert_eq!(v.visible.len(), 2);
            assert_eq!(v.list.selected_row(), None);
            v.message(Choice::Enter, cx);
            v.answer.is_some()
        })
        .unwrap()
    });
    assert!(waiting, "Return accepted a path while Insert was disabled");
}

#[test]
fn forget_reports_the_current_command_key() {
    let Some((_desk, picker, _run)) = open_saved("forget_reports_the_current_command_key") else { return };
    let hint = drawn(&picker, |cx| {
        let forget = cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr("Forget"))).unwrap();
        assert!(forget.enabled);
        forget.value
    });
    assert_eq!(hint.as_ref().map(|s| s.as_str()), Some(olo_kit::keys::Shortcut::command(14).label().as_str()));
}

#[test]
fn switching_off_history_while_browsing_removes_visits_from_search() {
    let Some((desk, picker, _run)) = open_saved("switching_off_history_while_browsing_removes_visits_from_search") else { return };
    let history = crate::alternate::profile().unwrap().join("recent-directories.json");
    let before = std::fs::read(&history).unwrap();
    let setting =
        drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.run_command("client.setting.terminal.path_browser.recent_paths", Some(json!({"value":false})), cx)).unwrap());
    desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, setting.finish()).await.unwrap().unwrap_or_else(|e| panic!("{}", e.message)) });
    assert!(!otalk::current().recent_paths());
    // The settings reply follows publication to the picker. Inspect the
    // next frame even on a client that never schedules a follow-up draw.
    drawn(&picker, |cx| {
        let visible = cx.update_main_view(|v: &mut PathPicker, _| (v.visible.len(), v.list.selected_row())).unwrap();
        assert_eq!(visible, (1, None), "turning off history must remove the selected visit");
        assert!(!cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr("Forget"))));
        let i = cx.agent_nodes().iter().position(|n| n.role == "TextInput").unwrap();
        assert!(cx.focus_agent_node(i));
    });
    drawn(&picker, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("Sa".into())));
    let end = Instant::now() + WAIT;
    loop {
        let filtered = drawn(&picker, |cx| {
            cx.update_main_view(|v: &mut PathPicker, _| {
                assert_eq!(v.visible.len(), 1);
                assert_eq!(v.visible[0].name, "Sample");
                assert!(v.directory.as_ref().unwrap().recent.is_empty());
                v.prefix == "Sa"
            })
            .unwrap()
        });
        if filtered {
            break;
        }
        assert!(Instant::now() < end, "the prefix was not applied");
        std::thread::yield_now();
    }
    drawn(&picker, |cx| {
        let selected = cx.update_main_view(|v: &mut PathPicker, _| v.list.selected_row()).unwrap();
        assert_eq!(selected, Some(0));
        assert!(cx.agent_nodes().iter().any(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr("Insert"))));
    });
    assert_eq!(std::fs::read(&history).unwrap(), before);
}

#[test]
fn a_replacement_control_closes_a_picker_with_private_rows() {
    let Some((desk, picker, run)) = open_saved("a_replacement_control_closes_a_picker_with_private_rows") else { return };
    let (new, mut later) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(31)));
    assert!(new.capabilities().account().is_none());
    attach(&desk, &new);
    handle_hub_notice(HubNotice::StateChanged);
    let result = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.expect("the picker did not close on a change of owner") });
    assert_eq!(result.unwrap_err().message, "The dialog closed.");
    wait_for_close(&picker);
    assert!(later.try_recv().is_err());
}

fn wait_for_close(picker: &WindowHandle<PathPicker>) {
    let end = Instant::now() + WAIT;
    loop {
        // A closed window drops the callback. A stuck looper still owns it.
        let (send, receive) = std::sync::mpsc::channel();
        picker.with(move |_| {
            let _ = send.send(());
        });
        match receive.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("the picker stopped responding"),
            Ok(()) => assert!(Instant::now() < end, "the picker stayed open"),
        }
        std::thread::yield_now();
    }
}

#[test]
fn another_session_with_the_same_block_id_cannot_inherit_a_picker() {
    let Some((desk, picker, run)) = open_saved("another_session_with_the_same_block_id_cannot_inherit_a_picker") else { return };
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("work").unwrap();
        let mut second = host.sessions["S"].clone();
        second.session_id = "other".into();
        host.sessions.insert("other".into(), second);
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "other".into(), label: "Other".into() });
        let block = crate::hub::BlockRuntime::new(80, 24, &state.active_theme());
        let key = BlockKey { host_key: "work".into(), session_id: "other".into(), block_id: "B".into() };
        state.blocks.insert(key, Arc::new(Mutex::new(block)));
    }
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("work".into(), "other".into()), cx)).unwrap());
    let selected = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.active_session.clone()).unwrap());
    assert_eq!(selected.as_deref(), Some("other"));
    let result = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.expect("the picker did not close on a change of owner") });
    assert_eq!(result.unwrap_err().message, "The dialog closed.");
    wait_for_close(&picker);
}
