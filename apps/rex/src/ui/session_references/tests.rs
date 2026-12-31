use super::*;
use crate::hub::HostRuntime;
use crate::ui::client_tests::{Desk, select_copy_test_pane};
use olo_kit::lint::drawn;

const WAIT: Duration = Duration::from_secs(5);

fn open_session(desk: &Desk) {
    let at = drawn(&desk.window, |cx| {
        cx.agent_nodes().into_iter().find(|row| row.role == "ListItem" && row.name.as_ref().is_some_and(|name| name.as_str() == "Review")).expect("inactive session").bounds.center()
    });
    for down in [true, false] {
        drawn(&desk.window, move |cx| cx.headless_button(at, MouseButton::Right, down)).recv_timeout(WAIT).unwrap();
    }
}

fn remote_view(label: &str) -> Value {
    json!({
        "session_id":"S", "revision":1, "label":"Review", "active_window_id":"main",
        "windows":[{"window_id":"main", "layers":[{"layer_id":"root", "kind":"tiled", "blocks":[{
            "block_id":"B", "creator_name":"com.superlogical.terminal", "flavor":"com.superlogical.terminal.shell", "label":label
        }]}]}]
    })
}

#[test]
fn an_inactive_session_loads_into_its_own_popup_without_switching_hosts() {
    let Some(desk) = Desk::open("ui::session_references::tests::an_inactive_session_loads_into_its_own_popup_without_switching_hosts") else { return };
    // Both servers use session S and block B. The active pane is on work.
    select_copy_test_pane(&desk);
    let (control, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests_at(Some(75)));
    let install = || {
        let mut host = HostRuntime::test_connected("lab west", HashMap::new());
        host.control = Some(control.clone());
        host.label = "Build".into();
        host.endpoint = Some(olo_rex_client::RexEndpoint::Unix(olo_xdg::state_runtime_dir().join("private-fixture.sock")));
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: "S".into(), label: "Review".into() });
        {
            let mut state = desk.hub.state.lock().unwrap();
            state.settings.sidebar_mode = SidebarMode::Sessions;
            state.hosts.insert(host.key.clone(), host);
            state.host_order = vec!["local".into(), "work".into(), "lab west".into()];
        }
        desk.window.update(|view, cx| {
            view.side_pane.set_collapsed(false);
            view.message(WinMsg::Redraw, cx);
        });
        drawn(&desk.window, |_| ());
    };
    install();
    let mut request = || {
        open_session(&desk);
        drawn(&desk.window, |cx| {
            let menu = menu::shown(cx).unwrap();
            assert!(!menu.find_action(WAITING).unwrap().enabled);
            assert!(menu.find_action("session.rename").unwrap().enabled && menu.find_action("session.close").unwrap().enabled);
        });
        let (request, reply) = desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, requests.recv()).await.expect("session.view").unwrap() });
        assert_eq!(request["method"], "session.view");
        assert_eq!(request["payload"]["session_id"], "S");
        reply
    };
    // Drive the fixture's current-thread runtime until the popup changes.
    let ready = || {
        desk.hub.rt.block_on(async {
            tokio::time::timeout(WAIT, async {
                loop {
                    tokio::task::yield_now().await;
                    if let Some(enabled) = drawn(&desk.window, |cx| menu::shown(cx)?.find_action("pane.copy_ref").map(|a| a.enabled)) {
                        break enabled;
                    }
                }
            })
            .await
            .expect("the session menu to finish loading")
        })
    };
    let stale = request();
    // Even an identical session on a replacement host cannot take this reply.
    install();
    stale.send(remote_view("Replaced")).unwrap();
    assert!(!ready());
    assert!(desk.hub.state.lock().unwrap().hosts["lab west"].sessions.is_empty());
    drawn(&desk.window, menu::put_away);

    let canceled = request();
    drawn(&desk.window, menu::put_away);
    let current = request();
    canceled.send(remote_view("Canceled")).unwrap();
    current.send(remote_view("Check #4")).unwrap();
    assert!(ready());
    assert!(drawn(&desk.window, |cx| menu::choose_shown(cx, "pane.copy_ref")));
    let (tx, rx) = std::sync::mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
    assert_eq!(rx.recv_timeout(WAIT).unwrap().as_deref(), Some("rex-agent://id%3Alab%20west/block:B?name=Check%20%234"));

    open_session(&desk);
    drawn(&desk.window, |cx| {
        assert!(menu::shown(cx).unwrap().find_action("pane.copy_ref").unwrap().enabled);
        menu::put_away(cx);
        cx.update_main_view(|view: &mut RexWindow, _| {
            assert_eq!(view.active_host, "work");
            assert_eq!(view.active_session.as_deref(), Some("S"));
        })
        .unwrap();
    });
}
