//! Check the report in the isolated workspace and what reaches the clipboard.
use super::*;

fn report() -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        let mut windows = olo_kit::ask_windows_with(WAIT, |cx, reply| {
            if cx.window_title() == olo_kit::words::of_text("Olo Rex Client Diagnostics") {
                cx.flush_then(move |cx| {
                    // Only the alert's own looper reads its painted text. The public tree stays empty.
                    let private = olo_kit::agent::tree(cx).nodes.is_empty();
                    let labels = cx.agent_nodes().into_iter().filter(|n| n.role == "Label").filter_map(|n| n.name).collect::<Vec<_>>();
                    let _ = reply.send((private, labels, cx.close_window_seen()));
                });
            }
        });
        if let Some((private, labels, closed)) = windows.pop() {
            assert!(windows.is_empty());
            closed.recv_timeout(WAIT).unwrap();
            assert!(private);
            let [message] = labels.as_slice() else { panic!("Expected one diagnostics paragraph, got {labels:?}") };
            return message.to_string();
        }
        assert!(Instant::now() < deadline, "Diagnostics did not open");
        std::thread::yield_now();
    }
}

#[test]
fn developer_mode_adds_platform_and_counts_to_the_protected_selected_host_report() {
    let Some(desk) = Desk::open("diagnostics::developer_mode_adds_platform_and_counts_to_the_protected_selected_host_report") else { return };
    let profile = crate::test_dir::new("rex-diagnostics-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let (peer, _requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(31)));
    {
        let mut host = crate::hub::HostRuntime::test_connected("lab", HashMap::new());
        host.control = Some(peer);
        host.label = "private label".into();
        host.endpoint_raw = "ssh://private.example".into();
        host.server_version = Some(olo_rex_client::ServerVersion { version: "1.0.1".into(), api_revision: 75, commit: "private commit".into(), ..Default::default() });
        host.keymap_diagnostics.push(olo_rex_client::KeymapDiagnostic { message: "private warning".into(), source: Some("/private/path".into()), ..Default::default() });
        let mut state = desk.hub.state.lock().unwrap();
        state.hosts.insert("lab".into(), host);
        state.hosts.get_mut("local").unwrap().server_version = Some(olo_rex_client::ServerVersion { version: "0.9.3".into(), api_revision: 69, ..Default::default() });
    }

    let run = |host: &'static str, id: &'static str, args: Option<Value>| {
        let result = drawn(&desk.window, move |cx| {
            cx.update_main_view(|view: &mut RexWindow, cx| {
                view.active_host = host.into();
                view.run_command(id, args, cx)
            })
            .unwrap()
        });
        desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, result.finish()).await.unwrap().unwrap_or_else(|e| panic!("{id}: {}", e.message)) })
    };
    let version = |server, maximum, api| format!("Olo Rex Client {}\nRex server {server}\nServer API maximum {maximum}\nSelected API {api}", env!("CARGO_PKG_VERSION"));
    for enabled in [false, true, false] {
        assert_eq!(run("local", "client.setting.developer.mode.enabled", Some(json!({"value":enabled}))), enabled);
        assert_eq!(crate::settings::otalk::current().developer_mode(), enabled);
        for (host, mut expected, warnings) in [("lab", version("1.0.1", 75, 31), 1), ("local", version("0.9.3", 69, 19), 0)] {
            if enabled {
                expected.push_str(&format!("\nPlatform · {} ({})", std::env::consts::OS, std::env::consts::ARCH));
                expected.push_str(&format!("\n0 sessions, 0 tabs, 0 panes\n{warnings} keyboard diagnostics"));
            }
            assert_eq!(run(host, "client.diagnostics", None), Value::Null);
            assert_eq!(report(), expected);
            assert_eq!(run(host, if enabled { "client.debug.copy" } else { "client.version.copy" }, None), Value::Null);
            let (tx, rx) = std::sync::mpsc::channel();
            olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
            assert_eq!(rx.recv_timeout(WAIT).unwrap().unwrap(), expected);
        }
    }
}

#[test]
fn the_german_report_and_its_clipboard_copy_keep_the_server_numbers() {
    let Some(desk) = Desk::open_otalk("diagnostics::the_german_report_and_its_clipboard_copy_keep_the_server_numbers") else { return };
    olo_kit::words::set("de");
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.server_version = Some(olo_rex_client::ServerVersion { version: "1.1.0-preview.4".into(), api_revision: 75, ..Default::default() });
    }
    let shown = format!("Olo Rex Client {}\nRex-Server 1.1.0-preview.4\nHöchste Server-API 75\nAusgewählte API 19", env!("CARGO_PKG_VERSION"));
    assert_eq!(desk.run("client.diagnostics"), Value::Null);
    assert_eq!(report(), shown);
    assert_eq!(desk.run("client.version.copy"), Value::Null);
    let (send, receive) = std::sync::mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| send.send(item.and_then(|i| i.text())).unwrap());
    assert_eq!(receive.recv_timeout(WAIT).unwrap().unwrap(), shown);
}

#[test]
fn debug_copy_has_a_localized_platform_line_and_omits_host_details() {
    let Some(desk) = Desk::open_otalk("diagnostics::debug_copy_has_a_localized_platform_line_and_omits_host_details") else { return };
    olo_kit::words::set("de");
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.label = "private label".into();
        host.endpoint_raw = "ssh://private.example".into();
        host.server_version = Some(olo_rex_client::ServerVersion { version: "0.9.3".into(), api_revision: 69, commit: "private commit".into(), ..Default::default() });
    }
    let platform = format!("Plattform · {} ({})", std::env::consts::OS, std::env::consts::ARCH);
    for (action, count) in [("client.version.copy", 0), ("client.debug.copy", 1)] {
        assert_eq!(desk.run(action), Value::Null);
        let (tx, rx) = std::sync::mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
        let text = rx.recv_timeout(WAIT).unwrap().unwrap();
        assert_eq!(text.lines().filter(|line| *line == platform).count(), count);
        assert!(text.contains(env!("CARGO_PKG_VERSION")) && text.contains("0.9.3"));
        assert!(!text.contains("private") && text.len() < 512);
    }
}

#[test]
fn a_reconnected_host_reports_only_its_new_api_and_validated_version() {
    let Some(desk) = Desk::open_otalk("diagnostics::a_reconnected_host_reports_only_its_new_api_and_validated_version") else { return };
    let (replacement, _requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(69)));
    let version = |version: &str| Some(olo_rex_client::ServerVersion { version: version.into(), api_revision: 75, ..Default::default() });
    let inspect = |state, connection, server, expected: &str| {
        {
            let mut hub = desk.hub.state.lock().unwrap();
            let host = hub.hosts.get_mut("local").unwrap();
            host.conn_state = state;
            host.control = connection;
            host.server_version = server;
        }
        assert_eq!(desk.run("client.diagnostics"), Value::Null);
        let shown = report();
        assert_eq!(shown, format!("Olo Rex Client {}\nRex server {expected}", env!("CARGO_PKG_VERSION")));
        assert_eq!(desk.run("client.version.copy"), Value::Null);
        let (tx, rx) = std::sync::mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
        assert_eq!(rx.recv_timeout(WAIT).unwrap().unwrap(), shown);
    };
    inspect(HostConnState::Connected, Some(desk.ctrl.clone()), version("0.9.3"), "0.9.3\nServer API maximum 75\nSelected API 19");
    inspect(HostConnState::Disconnected, None, None, "disconnected");
    inspect(HostConnState::Reconnecting { attempt: 1, last_error: "private endpoint".into() }, None, version("0.9.3"), "disconnected");
    inspect(HostConnState::Connected, Some(replacement.clone()), None, "unknown\nSelected API 69");
    inspect(HostConnState::Connected, Some(replacement.clone()), version("1.0.0\nprivate label"), "unknown\nServer API maximum 75\nSelected API 69");
    inspect(HostConnState::Connected, Some(replacement), version("1.1.0-preview.4"), "1.1.0-preview.4\nServer API maximum 75\nSelected API 69");
}
