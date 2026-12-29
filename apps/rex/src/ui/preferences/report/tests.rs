use super::*;
use crate::ui::client_tests::Desk;
use olo_kit::lint::drawn;

const WAIT: Duration = Duration::from_secs(5);

fn inspect(desk: &Desk) -> WindowHandle<Inspector> {
    let command = drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.run_command("client.diagnostics", None, cx)).unwrap());
    let result = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, command.finish()).await.unwrap().unwrap_or_else(|e| panic!("{}", e.message)) });
    assert_eq!(result, Value::Null);
    let until = Instant::now() + WAIT;
    loop {
        let mut windows = olo_kit::ask_windows(WAIT, |cx| (cx.window_title() == olo_kit::words::of_text(TITLE)).then(|| olo_kit::LocalWindow::<Inspector>::of(cx).handle(cx)));
        if let Some(window) = windows.pop() {
            assert!(windows.is_empty());
            return window;
        }
        assert!(Instant::now() < until, "No report window");
        std::thread::yield_now();
    }
}

fn page(window: &WindowHandle<Inspector>) -> (String, String) {
    drawn(window, |cx| {
        assert!(olo_kit::agent::tree(cx).nodes.is_empty());
        let nodes = cx.agent_nodes();
        let selected = nodes.iter().find(|n| n.role == "Tab" && n.selected == Some(true)).unwrap();
        let content = nodes.iter().find(|n| n.role == "Document").unwrap();
        (selected.name.as_ref().unwrap().to_string(), content.value.as_ref().unwrap().to_string())
    })
}

fn set_developer(desk: &Desk, developer: bool) {
    let command = drawn(&desk.window, move |cx| cx.update_main_view(|w: &mut RexWindow, cx| w.run_command("client.setting.developer.mode.enabled", Some(json!({"value":developer})), cx)).unwrap());
    assert_eq!(desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, command.finish()).await.unwrap() }).unwrap_or_else(|e| panic!("{}", e.message)), developer);
}

#[test]
fn the_protected_report_selects_requested_pages_and_omits_private_host_details() {
    let Some(desk) = Desk::open_otalk("ui::preferences::report::tests::the_protected_report_selects_requested_pages_and_omits_private_host_details") else { return };
    let layout = ReportBook::new(vec![
        ReportPage { title: "Versionen".into(), fields: vec![("server".into(), "Server".into())] },
        ReportPage { title: "Arbeitsbereich".into(), fields: vec![("warnings".into(), "Tastatur".into())] },
        ReportPage { title: "API".into(), fields: vec![("api".into(), "Ausgewählt".into()), ("server_max".into(), "Höchste Server-API".into())] },
    ])
    .unwrap();
    ReportBook::install(Some(layout));
    {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("local").unwrap();
        host.server_version = Some(olo_rex_client::ServerVersion { version: "1.0.1".into(), api_revision: 75, commit: "private revision".into(), ..Default::default() });
        host.keymap_diagnostics.push(olo_rex_client::KeymapDiagnostic { message: "private message".into(), ..Default::default() });
    }

    for developer in [false, true] {
        set_developer(&desk, developer);
        let window = inspect(&desk);
        assert_eq!(page(&window), ("Versionen".into(), "Server · 1.0.1".into()));
        let next = || drawn(&window, |cx| cx.headless_key("ctrl-tab")).recv_timeout(WAIT).unwrap();
        next();
        if developer {
            assert_eq!(page(&window), ("Arbeitsbereich".into(), "Tastatur · 1".into()));
            next();
        }
        assert_eq!(page(&window), ("API".into(), "Ausgewählt · 19\nHöchste Server-API · 75".into()));
        let at = drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "Tab").unwrap().bounds.center());
        for down in [true, false] {
            drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
        }
        assert_eq!(page(&window).0, "Versionen");
        drawn(&window, |cx| cx.close_window_seen()).recv_timeout(WAIT).unwrap();
    }
}

#[test]
fn a_report_cannot_request_a_raw_identity_or_the_contents_of_a_frame() {
    for source in ["server_socket", "managed_by", "restart_required", "pid", "session_id", "instance_id", "block_id", "reconnect_token", "frame", "last_error"] {
        let page = ReportPage { title: "Report".into(), fields: vec![(source.into(), "Status".into())] };
        assert!(ReportBook::new(vec![page]).is_err(), "{source}");
    }
}

#[test]
fn policy_sync_and_frame_values_are_private_snapshots_of_the_selected_workspace() {
    let Some(desk) = Desk::open_otalk("ui::preferences::report::tests::policy_sync_and_frame_values_are_private_snapshots_of_the_selected_workspace") else { return };
    olo_kit::words::set("de");
    let pane = crate::ui::client_tests::select_copy_test_pane(&desk);
    let fields = [
        ("server_min", "API"),
        ("managed", "Verwaltet"),
        ("restart_count", "Neustart"),
        ("exit_empty", "Beenden"),
        ("resumed", "Fortgesetzt"),
        ("listed_sessions", "Liste"),
        ("sessions", "Geladen"),
        ("session_revision", "Revision"),
        ("stream_state", "Datenstrom"),
        ("frame_rows", "Zeilen"),
        ("frame_images", "Bilder"),
    ];
    let layout = ReportPage { title: "Details".into(), fields: fields.into_iter().map(|(key, title)| (key.into(), title.into())).collect() };
    ReportBook::install(Some(ReportBook::new(vec![layout]).unwrap()));
    let control = {
        let mut state = desk.hub.state.lock().unwrap();
        let host = state.hosts.get_mut("work").unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "private session".into(), label: "private title".into() });
        host.sessions.get_mut("S").unwrap().revision = 42;
        host.server_status = Some(olo_rex_client::ServerStatus {
            instance_id: "private instance".into(),
            exit_empty: true,
            device_policy: Some(olo_rex_client::DevicePolicy {
                managed: true,
                managed_by: Some("private admin".into()),
                restart_required: vec![olo_rex_client::PolicySetting { name: "private field".into(), ..Default::default() }],
                ..Default::default()
            }),
            ..Default::default()
        });
        let control = host.control.as_mut().unwrap();
        Arc::make_mut(&mut control.welcome).client = Some(olo_rex_client::WelcomeClient { id: "private id".into(), reconnect_token: "private token".into(), resumed: true });
        control.clone()
    };
    let close = |window: &WindowHandle<Inspector>| drawn(window, |cx| cx.close_window_seen()).recv_timeout(WAIT).unwrap();
    let public = inspect(&desk);
    assert_eq!(page(&public).1, "API · 1");
    close(&public);

    set_developer(&desk, true);
    drawn(&desk.window, |_| ());
    let rows = {
        let mut block = pane.lock().unwrap();
        block.terminal.vt_write(b"private content");
        let _ = block.paint_frame(Instant::now(), false);
        assert!(block.frame.header.is_some() && !block.frame.order.is_empty());
        block.frame.order.len()
    };
    let report = inspect(&desk);
    let expected = format!("API · 1\nVerwaltet · Ja\nNeustart · 1\nBeenden · Ja\nFortgesetzt · Ja\nListe · 2\nGeladen · 1\nRevision · 42\nDatenstrom · Bereit\nZeilen · {rows}\nBilder · 0");
    assert_eq!(page(&report).1, expected);
    pane.lock().unwrap().test_failed_stream(control);
    assert_eq!(page(&report).1, expected);
    close(&report);
    let failed = inspect(&desk);
    assert_eq!(page(&failed).1, expected.replace("Bereit", "Fehlgeschlagen"));
    close(&failed);

    desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().conn_state = HostConnState::Reconnecting { attempt: 1, last_error: "private reason".into() };
    let offline = inspect(&desk);
    let text = page(&offline).1;
    assert_eq!(text.lines().next(), Some("API · Unbekannt"));
    assert_eq!(text.lines().filter(|line| line.ends_with(" · Nicht verfügbar")).count(), 10);
    assert!(!text.contains("private"));
    close(&offline);

    // An older server has a live connection but no policy or resumption record.
    drawn(&desk.window, |cx| {
        cx.update_main_view(|view: &mut RexWindow, cx| {
            view.active_host = "local".into();
            view.active_session = None;
            cx.invalidate();
        })
        .unwrap()
    });
    let other = inspect(&desk);
    let text = page(&other).1;
    assert_eq!(text.lines().filter(|line| line.ends_with(" · Nicht gemeldet")).count(), 4);
    assert!(text.contains("Liste · 0\nGeladen · 0\nRevision · Nicht verfügbar\nDatenstrom · Nicht verfügbar\nZeilen · Nicht verfügbar\nBilder · Nicht verfügbar"));
    close(&other);
}
