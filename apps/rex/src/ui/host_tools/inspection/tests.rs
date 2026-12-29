use super::*;
use olo_rex_client::{DevicePolicy, ListenerInfo, PairedDevice, PairingRequest, PairingStatus, PolicySetting, TailscaleHttps};
use serde_json::json;

fn value<'a>(rows: &'a Rows, label: &str) -> Option<&'a str> {
    rows.iter().find(|r| r.0 == label).map(|r| r.1.as_ref())
}

#[test]
fn a_permitted_setting_does_not_imply_an_anonymous_listener() {
    let mut status = ServerStatus::default();
    assert_eq!(value(&access_rows(&status), "Device policy"), Some(UNKNOWN));
    status.device_policy = Some(DevicePolicy {
        anonymous: Some(PolicyRule { allowed: true, ..Default::default() }),
        pairing: Some(PolicyRule { allowed: false, reason: Some("private reason".into()), ..Default::default() }),
        restart_required: vec![PolicySetting { name: "private preference".into(), ..Default::default() }],
        ..Default::default()
    });
    status.pairing = Some(PairingStatus {
        request: Some(PairingRequest { code: "private code".into(), ..Default::default() }),
        devices: vec![PairedDevice { name: Some("private device".into()), connected: true, ..Default::default() }, PairedDevice::default()],
        ..Default::default()
    });
    let rows = access_rows(&status);
    assert_eq!(value(&rows, "Listener access"), None);
    assert_eq!(value(&rows, "Device pairing"), Some("Blocked by policy"));
    assert_eq!(value(&rows, "Paired devices"), Some("2"));
    assert_eq!(value(&rows, "Connected devices"), Some("1"));
    assert_eq!(value(&rows, "Changes needing a restart"), Some("1"));
    assert!(!format!("{rows:?}").contains("private"));
    status.listeners = Some(vec![ListenerInfo { admission: Some("anonymous".into()), ..Default::default() }]);
    assert_eq!(value(&access_rows(&status), "Listener access"), Some("Accepts anonymous connections"));
}

#[test]
fn tailnet_reports_keep_login_material_and_addresses_out_of_the_view() {
    let network = TailscaleStatus {
        state: "needs_login".into(),
        dns_name: Some("private.invalid".into()),
        auth_url: Some("https://private.invalid".into()),
        tags: Some(vec!["private".into()]),
        https: Some(TailscaleHttps { state: "pending".into(), ..Default::default() }),
        ..Default::default()
    };
    let rows = network_rows(&network);
    assert!(!format!("{rows:?}").contains("private"));
    assert_eq!(value(&rows, "Server connection"), Some("Sign-in required"));
    assert_eq!(value(&rows, "HTTPS"), Some("Pending"));
    assert_eq!(value(&rows, "Outbound connections"), Some(UNKNOWN));
    let hub = RexHub::test_offline(|_| {});
    let (client, _rpc) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut host = HostRuntime::test_connected("private", Default::default());
    host.server_status = Some(ServerStatus { tailscale: Some(network), ..Default::default() });
    let mut flags = vec![];
    report(&mut flags, &host, &client);
    assert_eq!(flags, ["server", "tailnet", "network-login"]);
    host.tailscale = Some(TailscaleStatus { state: "running".into(), ..Default::default() });
    flags.clear();
    report(&mut flags, &host, &client);
    assert_eq!(flags, ["server", "tailnet"]);
}

#[test]
fn a_reply_from_the_previous_connection_cannot_describe_its_replacement() {
    let hub = RexHub::test_offline(|_| {});
    let (before, _a) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let (after, _b) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let mut host = HostRuntime::test_connected("same", Default::default());
    host.control = Some(before.clone());
    hub.state.lock().unwrap().hosts.insert("same".to_owned(), host);
    assert!(current(&hub, "same", &before, Topic::Build));
    hub.state.lock().unwrap().hosts.get_mut("same").unwrap().control = Some(after.clone());
    assert!(!current(&hub, "same", &before, Topic::Build));
    assert!(current(&hub, "same", &after, Topic::Build));
}

#[test]
fn resource_checks_require_the_original_local_server_and_a_supported_api() {
    use olo_rex_client::RexEndpoint;
    let hub = RexHub::test_offline(|_| {});
    let (client, _rpc) = hub.rt.block_on(hub.test_requests_at(Some(75)));
    let (older, mut old_rpc) = hub.rt.block_on(hub.test_requests_at(Some(69)));
    let mut host = HostRuntime::test_connected("local", Default::default());
    host.control = Some(client.clone());
    host.is_local = true;
    host.endpoint = Some(RexEndpoint::Local { autostart: true });
    assert!(connected(&host, Topic::Resources).is_none());
    host.server_socket = Some("/private/rex.sock".into());
    host.control = Some(older.clone());
    assert!(connected(&host, Topic::Resources).is_none());
    assert_eq!(hub.rt.block_on(read(Topic::Resources, &older)).unwrap_err(), NO_RESOURCES);
    assert!(old_rpc.try_recv().is_err());
    host.control = Some(client.clone());
    hub.state.lock().unwrap().hosts.insert("local".into(), host);
    assert!(current(&hub, "local", &client, Topic::Resources));
    hub.state.lock().unwrap().hosts.get_mut("local").unwrap().endpoint = Some(RexEndpoint::Unix("/private/rex.sock".into()));
    assert!(!current(&hub, "local", &client, Topic::Resources));
    assert!(current(&hub, "local", &client, Topic::Build));
}

#[test]
fn running_server_explains_missing_actions_without_asking_for_more_data() {
    use olo_rex_client::ApiRange;
    let test = "ui::host_tools::inspection::tests::running_server_explains_missing_actions_without_asking_for_more_data";
    if !crate::ui::client_tests::isolated_in(test, false, Some("en")) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let root = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("test-profile");
    crate::HostedRex::prepare(&root).unwrap();
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let full = ApiRange { min: 1, max: 75 };
        for (offered, served, selected, reason) in [
            (ApiRange::pinned(31), full, 31, "Needs API 75. The client offered up to 31."),
            (full, ApiRange { min: 1, max: 69 }, 69, "Needs API 75. The server supports up to 69."),
            (full, full, 69, "Needs API 75. This connection uses 69."),
        ] {
            let (client, mut requests) = hub.test_requests_between(offered, served, selected).await.unwrap();
            let report = Report::new(Topic::Build, &client, true, Rows::new());
            assert_eq!(value(&report.unavailable, "Server Resources"), Some(reason));
            assert_eq!(report.unavailable.len(), 1);
            assert!(Report::new(Topic::Build, &client, false, Rows::new()).unavailable.is_empty());
            assert!(Report::new(Topic::Access, &client, true, Rows::new()).unavailable.is_empty());
            assert!(requests.try_recv().is_err());
        }

        let (client, mut requests) = hub.test_requests_between(full, full, 75).await.unwrap();
        assert!(unavailable(&client, true).is_empty());
        let server = async {
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "help.all");
            reply
                .send(json!({"methods":[
                    {"name":"server.status"}, {"name":"server.version"}, {"name":"server.diagnostics"},
                    {"name":"session.transfer_window"}, {"name":"session.new_window"}, {"name":"session.move_block"},
                    {"name":"block.method"}, {"name":"block.close"}, {"name":"private.host.method"}
                ]}))
                .unwrap();
        };
        let (help, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(client.call_raw("help.all", None), server) }).await.unwrap();
        help.unwrap();
        let rows = unavailable(&client, true);
        assert_eq!(rows.len(), 1);
        assert_eq!(value(&rows, "Undo Close"), Some("The server didn’t offer this action."));
        assert_eq!(limitation(&client.capabilities(), false, 31).to_string(), "This client doesn’t support this action.");
        assert!(!format!("{rows:?}").contains("private"));
        olo_kit::words::set("de");
        let rows = unavailable(&client, true);
        assert_eq!(olo_kit::words::tr(rows[0].0), "Schließen rückgängig machen");
        assert_eq!(rows[0].1.to_string(), "Der Server hat diese Aktion nicht angeboten.");
        olo_kit::words::set("en");
        assert!(requests.try_recv().is_err());
        client.close();
        tokio::time::timeout(Duration::from_secs(5), client.disconnected()).await.unwrap();
        assert!(unavailable(&client, true).is_empty());
    });
}

#[test]
fn the_running_server_report_fits_a_small_screen_with_localized_limits() {
    use olo_kit::{lint, theme, words};
    use olo_rex_client::ApiRange;
    use olo_theme::ThemeMode;

    let test = "ui::host_tools::inspection::tests::the_running_server_report_fits_a_small_screen_with_localized_limits";
    if !crate::ui::client_tests::isolated_in(test, false, Some("de")) {
        return;
    }
    let mut lint = lint::Lint::new();
    let root = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("test-profile");
    crate::HostedRex::prepare(&root).unwrap();
    let hub = RexHub::test_offline(|_| {});
    words::set("de");
    assert_eq!(words::tr("Unavailable"), "Nicht verfügbar");

    // The smallest screen leaves 736 points under the tab and frame.
    // Limit the width to the space the dialog asks for.
    const ROOM: f32 = 736.;
    lint::set_room_for_tests(Some(ROOM));
    lint::set_room_across_for_tests(Some(480.));
    let full = ApiRange { min: 1, max: 75 };
    let cases = [
        (ApiRange::pinned(31), full, 31, 1, "API 75 erforderlich. Der Client bot höchstens 31 an."),
        (full, ApiRange { min: 1, max: 69 }, 69, 1, "API 75 erforderlich. Der Server unterstützt bis zu 69."),
        (full, full, 69, 1, "API 75 erforderlich. Diese Verbindung verwendet 69."),
        (full, full, 75, 0, ""),
        (full, full, 75, 5, "Der Server hat diese Aktion nicht angeboten."),
    ];
    let heights = cases.map(|(offered, served, selected, missing, reason)| {
        let (client, mut requests) = hub.rt.block_on(hub.test_requests_between(offered, served, selected)).unwrap();
        if missing == 5 {
            hub.rt.block_on(async {
                let server = async {
                    let (request, reply) = requests.recv().await.unwrap();
                    assert_eq!(request["method"], "help.all");
                    reply.send(json!({"methods":[{"name":"server.status"},{"name":"server.version"}]})).unwrap();
                };
                let (help, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(client.call_raw("help.all", None), server) }).await.unwrap();
                help.unwrap();
            });
        }
        let status = ServerStatus { pid: 321, started_at: "2026-12-01T10:20:30+00:00".into(), session_count: 12, exit_empty: true, ..Default::default() };
        let version = ServerVersion {
            version: (if served.max == 69 { "1.1.0-preview.4" } else { "1.1.0-snapshot.3930" }).into(),
            platform: "linux_amd64".into(),
            commit: "b".repeat(40),
            dirty: true,
            ..Default::default()
        };
        let report = Report::new(Topic::Build, &client, true, build_rows(&status, Some(&version), &client.capabilities()));
        assert_eq!(report.rows.len(), 11);
        assert_eq!(report.unavailable.len(), missing);
        assert!(report.unavailable.iter().all(|(label, why)| words::tr(*label) != *label && why.as_ref() == reason));
        let Report { rows, unavailable } = report;

        // Keep the report protected. Only use the window size, scroll
        // extent and the kit’s layout checks. There is no live reader.
        let disconnect = hub.spawn(async {});
        let build = move |cx: &mut Cx<Inspection>| {
            olo_kit::agent::protect(cx, true);
            Inspection {
                key: "fixture".into(),
                client: client.clone(),
                screen: None,
                topic: Topic::Build,
                result: Some(Ok(Report { rows: rows.clone(), unavailable: unavailable.clone() })),
                request: None,
                disconnect: disconnect.clone(),
            }
        };
        let options = Topic::Build.options();
        let issues = lint.window(&options, build.clone());
        if let Some(issue) = issues.first() {
            panic!("API {selected}, {missing} unavailable, {} at {}×, {}", issue.look, issue.scale, issue.kind);
        }

        let mut heights = Vec::new();
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            theme::set_standalone_mode(mode);
            let window = olo_kit::open_window(options.clone(), build.clone());
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
                lint::until_drawn(&window, "the report scale", move |_, cx| cx.scale_factor() == scale);
                lint::settle(&window);
                let (size, overflow) = lint::drawn(&window, |cx| (cx.viewport_size(), lint::frame_scroll(cx.window_id()).map(|(_, limit)| limit)));
                let (width, height) = (f32::from(size.width), f32::from(size.height));
                assert!((width - 480.).abs() <= 0.5 && height > 1. && height <= ROOM + 0.5, "API {selected} at {scale}×, {width} × {height}");
                assert!(overflow.is_none_or(|s| f32::from(s.width) <= 0.5 && f32::from(s.height) <= 0.5), "API {selected} at {scale}× scrolled");
                heights.push(height);
            }
            window.close();
        }
        assert!(requests.try_recv().is_err());
        heights
    });
    lint::set_room_for_tests(None);
    lint::set_room_across_for_tests(None);
    let [client, server, connection, available, omitted] = heights;
    for i in 0..available.len() {
        for one in [&client, &server, &connection] {
            assert!(available[i] < one[i] && one[i] < omitted[i], "the report must fit the number of unavailable actions");
        }
    }
}

#[test]
fn a_catalog_without_diagnostics_prevents_the_optional_request() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (client, mut requests) = hub.test_requests_at(Some(75)).await;
        let server = async {
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "help.all");
            reply.send(json!({"methods":[{"name":"server.status"}]})).unwrap();
        };
        let (help, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(client.call_raw("help.all", None), server) }).await.unwrap();
        help.unwrap();
        assert!(!client.capabilities().can_request_local_diagnostics());
        assert_eq!(read(Topic::Resources, &client).await.unwrap_err(), NO_RESOURCES);
        assert!(matches!(client.call_raw("server.diagnostics", None).await, Err(olo_rex_client::RexError::Unavailable(_))));
        assert!(requests.try_recv().is_err());
    });
}

#[test]
fn local_resource_reports_keep_only_counts_from_the_current_instance() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (client, mut requests) = hub.test_requests_at(Some(75)).await;
        let mut data = json!({
            "pid":9,"instance_id":"private instance",
            "counts":{"sessions":1,"windows":2,"blocks":3,"clients":4,"attachments":0,"data_streams":5},
            "process":{"memory_bytes":1234,"open_files":42,"memory_kind":"private"},
            "sessions":{"top":[{"title":"private"}]}, "terminals":{"top":[{"title":"private"}]}
        });
        let server = async {
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "server.status");
            reply.send(json!({"pid":9,"instance_id":"private instance"})).unwrap();
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "server.diagnostics");
            assert_eq!(request["payload"], json!({}));
            reply.send(data.clone()).unwrap();
        };
        let (answer, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(read(Topic::Resources, &client), server) }).await.unwrap();
        let rows = answer.unwrap();
        assert!(requests.try_recv().is_err());
        assert_eq!(rows.len(), 8);
        assert_eq!(value(&rows, "Memory (bytes)"), Some("1234"));
        assert_eq!(value(&rows, "Open file count"), Some("42"));
        assert_eq!(value(&rows, "Control clients"), Some("4"));
        assert_eq!(value(&rows, "Session attachments"), Some("0"));
        assert!(!format!("{rows:?}").contains("private"));
        let status = ServerStatus { pid: 9, instance_id: "private instance".to_owned(), ..Default::default() };
        data["process"] = json!(null);
        assert_eq!(resource_rows(&status, &data).unwrap().len(), 6);
        data["counts"]["clients"] = json!("private");
        assert_eq!(resource_rows(&status, &data).unwrap_err(), NO_RESOURCES);
        data["pid"] = json!(10);
        assert_eq!(resource_rows(&status, &data).unwrap_err(), GONE);
        data["pid"] = json!(9);
        data["instance_id"] = json!("replacement");
        assert_eq!(resource_rows(&status, &data).unwrap_err(), GONE);
    });
}

#[test]
fn inspecting_a_build_asks_only_for_status_and_version_on_the_selected_connection() {
    use super::super::Facts;
    use olo_rex_client::{ApiRange, RexEndpoint};

    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let offered = ApiRange { min: 19, max: 31 };
        let served = ApiRange { min: 1, max: 75 };
        let (client, mut requests) = hub.test_requests_between(offered, served, 31).await.unwrap();
        let mut host = HostRuntime::test_connected("local", Default::default());
        host.is_local = true;
        host.endpoint = Some(RexEndpoint::Local { autostart: true });
        host.server_socket = Some("/private/rex.sock".into());
        host.control = Some(client.clone());
        {
            let mut state = hub.state.lock().unwrap();
            state.hosts.insert("local".into(), host);
            let shown = Facts::from_state(&state, "local", false);
            assert!(shown.0.contains(&"older-api"));
            assert!(shown.admits("host-details"));
            assert!(shown.admits("host-access"));
            assert!(!shown.admits("host-resources"));
        }
        assert!(current(&hub, "local", &client, Topic::Build));
        assert!(!current(&hub, "local", &client, Topic::Resources));
        assert_eq!(read(Topic::Resources, &client).await.unwrap_err(), NO_RESOURCES);
        assert!(requests.try_recv().is_err());
        let server = async {
            let (status, reply) = requests.recv().await.unwrap();
            assert_eq!(status["method"], "server.status");
            reply.send(json!({"pid":321, "instance_id":"private instance", "session_count":3, "started_at":"2026-12-01T10:20:30Z", "exit_empty":true})).unwrap();
            let (version, reply) = requests.recv().await.unwrap();
            assert_eq!(version["method"], "server.version");
            reply.send(json!({"rex_version":"1.1.0-snapshot.3930","platform":"linux_amd64","commit":"b".repeat(40),"api_revision":75})).unwrap();
        };
        let (answer, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(read(Topic::Build, &client), server) }).await.unwrap();
        let rows = answer.unwrap();
        assert!(requests.try_recv().is_err());
        assert_eq!(value(&rows, "Selected API"), Some("31"));
        let range = |api: ApiRange| olo_kit::tr!("{} to {}", api.min, api.max).to_string();
        assert_eq!(value(&rows, "Client API range"), Some(range(offered).as_str()));
        assert_eq!(value(&rows, "Server API range"), Some(range(served).as_str()));
        assert_eq!(value(&rows, "Running version"), Some("1.1.0-snapshot.3930"));
        assert_eq!(value(&rows, "Commit"), Some("bbbbbbbbbbbb"));
        assert_eq!(value(&rows, "Process ID"), Some("321"));
        assert_eq!(value(&rows, "Started"), Some("2026-12-01T10:20:30Z"));
        assert_eq!(value(&rows, "Platform"), Some("linux_amd64"));
        assert_eq!(value(&rows, "Stop when empty"), Some("Yes"));
        assert_eq!(value(&rows, "Open sessions"), Some("3"));
        assert!(!format!("{rows:?}").contains("private"));
        let broken = ServerVersion { version: "1\nprivate".into(), platform: "/private".into(), commit: "private".repeat(6), ..Default::default() };
        let rows = build_rows(&ServerStatus::default(), Some(&broken), &client.capabilities());
        assert_eq!(value(&rows, "Running version"), Some(UNKNOWN));
        assert!(!format!("{rows:?}").contains("private"));

        // The connection can close before the hub records its new state.
        client.close();
        tokio::time::timeout(Duration::from_secs(5), client.disconnected()).await.unwrap();
        assert!(!current(&hub, "local", &client, Topic::Build));
        let waiting = Facts::from_state(&hub.state.lock().unwrap(), "local", false);
        assert!(!waiting.admits("host-details"));
        assert!(!waiting.admits("host-access"));
        assert!(!waiting.admits("host-restart"));

        // Reconnecting to the same endpoint can select a later revision.
        let (replacement, mut incoming) = hub.test_requests_between(served, served, 75).await.unwrap();
        let ready = {
            let mut state = hub.state.lock().unwrap();
            state.hosts.get_mut("local").unwrap().control = Some(replacement.clone());
            Facts::from_state(&state, "local", false)
        };
        assert!(!ready.0.contains(&"older-api"));
        assert!(ready.admits("host-resources"));
        assert!(!current(&hub, "local", &client, Topic::Resources));
        assert!(current(&hub, "local", &replacement, Topic::Resources));
        assert!(incoming.try_recv().is_err());
    });
}

#[test]
fn disjoint_api_ranges_leave_only_offline_inspection_and_repair() {
    use super::super::Facts;
    use olo_rex_client::{ApiRange, RexError};

    let hub = RexHub::test_offline(|_| {});
    let older = ApiRange { min: 1, max: 19 };
    let newer = ApiRange { min: 31, max: 75 };
    for (offered, served, selected, advice) in [(older, newer, 31, "Update Olo Rex Client"), (newer, older, 19, "Update the Rex server")] {
        let result = hub.rt.block_on(hub.test_requests_between(offered, served, selected));
        let Err(RexError::Protocol(reason)) = result else { panic!("expected a rejected version selection") };
        assert!(reason.contains(advice), "{reason}");
        let mut host = HostRuntime::test_connected("remote", Default::default());
        host.endpoint_raw = "ssh://alice@build.example".into();
        host.conn_state = HostConnState::Error(reason);
        assert!(connected(&host, Topic::Build).is_none());
        let mut state = hub.state.lock().unwrap();
        state.hosts.insert("remote".into(), host);
        let shown = Facts::from_state(&state, "remote", false);
        assert_eq!(shown.event(), "hosts:remote failed ssh manage");
        for id in ["host-details", "host-access", "host-restart", "host-resources", "host-new-session"] {
            assert!(!shown.admits(id), "{id}");
        }
        for id in ["host-connect", "host-diagnostics", "host-server", "host-update"] {
            assert!(shown.admits(id), "{id}");
        }
    }
}
