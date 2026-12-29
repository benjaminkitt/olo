//! Keep the actual focus request queued while a newer session view arrives.
use super::*;

const WINDOW: &str = "session.focus_window";
const PANE: &str = "session.focus_block";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    None,
    Gone,
    MidSwitch,
    Replaced,
    Ordinary,
}

#[test]
fn a_queued_alert_cannot_select_a_sibling_or_replacement_pane() {
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture("hub::tests::alert_focus::a_queued_alert_cannot_select_a_sibling_or_replacement_pane") else { return };
    use Change::*;
    for (change, expected) in [(Change::None, &[WINDOW, PANE][..]), (Ordinary, &[WINDOW, PANE]), (Gone, &[]), (Replaced, &[]), (MidSwitch, &[WINDOW])] {
        let (sent, selected, pending) = hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(3), run(&hub, change)).await.unwrap_or_else(|_| panic!("Focus timed out for {change:?}")) });
        assert_eq!(sent, expected, "{change:?} selected {selected} with pending focus {pending}");
        if matches!(change, Gone | MidSwitch) {
            assert_eq!(selected, "home");
            assert!(!pending);
        }
    }
}

async fn run(hub: &RexHub, change: Change) -> (Vec<String>, String, bool) {
    let (ctrl, mut requests) = hub.test_requests().await;
    let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
    let key = |id: &str| BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: id.into() };
    let task = key("task");
    let mut view: SessionView = serde_json::from_value(json!({
        "session_id":"s", "revision":1, "label":"Studio", "active_window_id":"home", "windows":[
            {"window_id":"home","focused_block_id":"first","layers":[{"kind":"tiled","layer_id":"top","blocks":[{"block_id":"first"}]}]},
            {"window_id":"report","focused_block_id":"other","layers":[{"kind":"tiled","layer_id":"work","blocks":[{"block_id":"task"},{"block_id":"other"}]}]}
        ]
    }))
    .unwrap();
    let pane = || {
        let mut pane = BlockRuntime::new(40, 10, &olo_rex_vt::TerminalTheme::default());
        pane.data_connected = true;
        Arc::new(Mutex::new(pane))
    };
    let reporter = {
        let mut st = hub.state.lock().unwrap();
        let mut host = HostRuntime::test_connected("local", HashMap::from([("s".to_owned(), view.clone())]));
        host.control = Some(ctrl.clone());
        host.window_tx = Some(tx);
        host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Studio".into() });
        st.hosts.insert("local".into(), host);
        for id in ["first", "other", "task"] {
            st.blocks.insert(key(id), pane());
        }
        crate::attention::Owner::capture(&st, &task).unwrap()
    };
    if change == Change::Ordinary {
        hub.focus_block("local", "s", "task");
    } else {
        assert!(hub.select_alert(&task, "report", &reporter));
    }
    let HostWindowOp::Focus { session_id, switch, target } = queue.try_recv().unwrap() else { panic!("Expected queued focus.") };
    assert!(switch);
    view.revision += 1;
    view.windows[1].layers[0].blocks.retain(|b| b.block_id != "task");
    let ep = RexEndpoint::Unix(PathBuf::new());
    let remove = || hub.inner.ingest_session("local", &ctrl, &ep, view.clone(), 2, &[]);
    match change {
        Change::Gone => remove().await,
        Change::Replaced | Change::Ordinary => {
            hub.state.lock().unwrap().blocks.insert(task, pane());
        }
        _ => {}
    }
    let send = target.send(&hub.inner, &ctrl, &session_id, switch);
    tokio::pin!(send);
    let mut sent = Vec::new();
    loop {
        tokio::select! {
            () = &mut send => break,
            Some((request, reply)) = requests.recv() => {
                let method = request["method"].as_str().unwrap();
                if change == Change::MidSwitch && method == WINDOW {
                    remove().await;
                }
                sent.push(method.to_owned());
                reply.send(json!({})).unwrap();
            }
        }
    }
    let st = hub.state.lock().unwrap();
    let host = &st.hosts["local"];
    (sent, host.sessions["s"].active_window_id.clone().unwrap(), host.pending_focus.contains_key("s"))
}
