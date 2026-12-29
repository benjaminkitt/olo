//! Exercise the workspace queue, including normal events before an RPC completes.
//! The two synthetic sessions have no terminal streams or real programs.
use super::*;

fn key(session: &str, block: &str) -> BlockKey {
    BlockKey { host_key: "lab".into(), session_id: session.into(), block_id: block.into() }
}

fn tab(id: &str, pane: &str) -> Value {
    json!({"window_id":id,"focused_block_id":pane,"layers":[{"kind":"tiled","layer_id":id,
        "blocks":[{"block_id":pane,"creator_name":"fixture","owner":"other-owner"}]}]})
}

fn views(n: u64) -> (SessionView, SessionView) {
    let mut source = vec![tab("keep", "shell")];
    let mut destination = vec![tab("other", "untouched")];
    if n == 0 {
        source.insert(0, tab("child", "job"));
    } else {
        destination.push(tab("child", "job"));
    }
    if n < 2 {
        source.insert(0, tab("top", "root"));
    } else {
        destination.insert(1, tab("top", "root"));
    }
    for source_tab in &mut source {
        source_tab["layers"][0]["blocks"][0]["owner"] = Value::Null;
    }
    let view = |id: &str, revision: u64, active: &str, tabs: Vec<Value>| serde_json::from_value(json!({"session_id":id,"revision":revision,"active_window_id":active,"windows":tabs})).unwrap();
    (view("s", 10 + n, if n == 2 { "keep" } else { "top" }, source), view("d", 20 + n, if n == 2 { "top" } else { "other" }, destination))
}

async fn run(hub: &Arc<RexHub>, case: &str) {
    let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
    let ep = RexEndpoint::Unix(PathBuf::new());
    let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
    let mut host = HostRuntime::test_connected("lab", HashMap::new());
    host.control = Some(ctrl.clone());
    host.window_tx = Some(tx);
    host.session_summaries = ["s", "d"].map(|id| SessionSummary { session_id: id.into(), label: id.into() }).into();
    {
        let mut st = hub.state.lock().unwrap();
        st.hosts.insert("lab".into(), host);
        st.blocks.clear();
        st.subagents.entries = vec![
            serde_json::from_value(json!({
                "host_key":"lab","session_id":"s","id":"held","window_id":"child","block_id":"job","parent_window_id":"top",
                "cli":"command","title":"Shell","model":"","effort":"","tab":true
            }))
            .unwrap(),
        ];
    }
    let (mut src, mut dst) = views(0);
    for initial in [&src, &dst] {
        hub.inner.ingest_session("lab", &ctrl, &ep, initial.clone(), 1, &[]).await;
    }
    let original = {
        let st = hub.state.lock().unwrap();
        for id in ["root", "job"] {
            let mut pane = st.blocks[&key("s", id)].lock().unwrap();
            assert!(!pane.other_size_owner);
            pane.set_user_unread(true);
        }
        st.blocks[&key("d", "untouched")].clone()
    };
    let report = matches!(case, "report" | "late" | "rejected report" | "cancelled report" | "reconnected report") || case.starts_with("first ");
    if report {
        let state = hub.state.lock().unwrap();
        let mut task = state.blocks[&key("s", "job")].lock().unwrap();
        assert!(announce(&mut task, 2, 10, 7, "During"));
        task.set_user_unread(false);
    }
    let answer = hub.workspace_edit("lab", &src, Edit::Transfer { to: "d".into() }, None);
    let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
    let mut sent = 0;
    let mut worker = Box::pin(job.run(&hub.inner, "lab", &ctrl, &ep));
    loop {
        let (call, reply) = tokio::select! {
            _ = &mut worker => break,
            Some(rpc) = wire.recv() => rpc,
        };
        let args = &call["payload"];
        let result = match call["method"].as_str().unwrap() {
            "session.attach" => {
                assert_eq!(args["session_id"], "d");
                json!({"client_id":"client","view":dst})
            }
            "session.view" => match args["session_id"].as_str().unwrap() {
                "s" => json!(src),
                "d" if case == "wrong view" => {
                    let mut unrelated = json!(dst);
                    unrelated["session_id"] = json!("s");
                    unrelated
                }
                "d" => json!(dst),
                sid => panic!("Unexpected session {sid}"),
            },
            "session.transfer_window" => {
                sent += 1;
                assert_eq!(args["session_id"], "s");
                assert_eq!(args["to_session_id"], "d");
                if sent == 1 {
                    assert_eq!(args["window_id"], "child");
                    assert_eq!(args["focus"], false);
                    (src, dst) = views(1);
                    let response = json!({"revision":11,"to_revision":21});
                    if case == "another client" {
                        (src, dst) = views(2);
                    }
                    let mut arriving = dst.clone();
                    if case == "replacement" {
                        // The ordered event beats the older view response.
                        arriving.revision = 22;
                        arriving.windows[1] = serde_json::from_value(tab("child", "different")).unwrap();
                    }
                    if case != "wrong view" {
                        hub.inner.ingest_session("lab", &ctrl, &ep, arriving, 2, &[]).await;
                    }
                    hub.inner.ingest_session("lab", &ctrl, &ep, src.clone(), 2, &[]).await;
                    if case == "cancelled report" {
                        drop(worker);
                        let state = hub.state.lock().unwrap();
                        assert!(state.hosts["lab"].placement.incoming.upgrade().is_none());
                        assert!(announce(&mut state.blocks[&key("d", "job")].lock().unwrap(), 3, 10, 7, "During"));
                        return;
                    }
                    if case == "report" {
                        let state = hub.state.lock().unwrap();
                        let mut task = state.blocks[&key("d", "job")].lock().unwrap();
                        verify_reports(&mut task);
                    }
                    match case {
                        "removed" => {
                            let mut st = hub.state.lock().unwrap();
                            let h = st.hosts.get_mut("lab").unwrap();
                            h.session_summaries.retain(|s| s.session_id != "d");
                            h.sessions.remove("d");
                            st.retain_blocks(|key| key.session_id != "d");
                        }
                        "reconnected" | "reconnected report" => {
                            let (other, _wire) = hub.test_requests_at(Some(31)).await;
                            hub.state.lock().unwrap().hosts.get_mut("lab").unwrap().control = Some(other);
                        }
                        "read" => hub.state.lock().unwrap().blocks[&key("d", "job")].lock().unwrap().set_user_unread(false),
                        _ => {}
                    }
                    if case == "rejected report" { json!({"$test_rpc_error":{"code":"not_found","status":404,"message":"Tab moved"}}) } else { response }
                } else {
                    assert_eq!(sent, 2, "Retried a transfer in {case}");
                    assert!(!matches!(case, "replacement" | "another client" | "removed" | "reconnected" | "wrong view"), "Sent the selected tab after {case}");
                    assert_eq!(args["window_id"], "top");
                    assert_eq!(args["before_window_id"], "child");
                    assert_eq!(args["focus"], true);
                    if case != "partial" {
                        (src, dst) = views(2);
                    }
                    if case == "selection" {
                        dst.active_window_id = Some("other".into());
                    }
                    if case == "refused" {
                        // A different caller moved the same tab first.
                        // These views cannot override an explicit refusal.
                        json!({"$test_rpc_error":{"code":"not_found","status":404,"message":"Tab moved"}})
                    } else if report || matches!(case, "complete" | "selection" | "read") {
                        json!({"revision":12,"to_revision":22})
                    } else {
                        // A missing field cannot tell us if the server acted.
                        json!({"revision":12})
                    }
                }
            }
            op => panic!("Unexpected request {op}"),
        };
        reply.send(result).unwrap();
    }
    let result = answer.await;
    let state = hub.state.lock().unwrap();
    let host = &state.hosts["lab"];
    assert!(host.placement.incoming.upgrade().is_none(), "The transfer outlived the request in {case}");
    if report {
        let mut task = state.blocks[&key("d", "job")].lock().unwrap();
        if matches!(case, "rejected report" | "reconnected report") {
            assert!(result.is_err());
            assert!(announce(&mut task, 3, 10, 7, "During"), "The refused transfer suppressed a different program’s notice.");
        } else {
            result.unwrap();
            match case {
                "late" => verify_reports(&mut task),
                "first time" => assert!(announce(&mut task, 3, 11, 7, "During")),
                "first owner" => assert!(announce(&mut task, 3, 10, 8, "During")),
                "first message" => assert!(announce(&mut task, 3, 10, 7, "Updated")),
                "first removal" => {
                    let clear = StatusUpdate::Remove(vec!["build".into()]);
                    assert!(apply_program_status(&mut task, 3, clear, crate::settings::Notices::default()).is_none());
                    assert!(announce(&mut task, 4, 10, 7, "During"));
                }
                "first snapshot" => {
                    task.status_snapshot(Some(olo_rex_client::RpcResult { seq: 3, payload: Vec::new() }));
                    assert!(announce(&mut task, 4, 10, 7, "During"));
                }
                "report" => {}
                _ => unreachable!(),
            }
        }
        return;
    }
    if matches!(case, "removed" | "reconnected" | "wrong view") {
        assert_eq!(sent, 1);
        assert!(result.is_err());
        assert_eq!(host.sessions["s"].active_window_id.as_deref(), Some("top"));
        assert!(state.blocks[&key("s", "root")].lock().unwrap().explicit_unread);
        assert_eq!(state.subagents.entries[0].session_id, "s");
        match case {
            "removed" => assert!(!host.sessions.contains_key("d")),
            "reconnected" => assert!(!state.blocks[&key("d", "job")].lock().unwrap().explicit_unread),
            _ => assert!(!state.blocks.contains_key(&key("d", "job"))),
        }
        return;
    }
    let (left, right) = (&host.sessions["s"], &host.sessions["d"]);
    assert!(Arc::ptr_eq(&original, &state.blocks[&key("d", "untouched")]));
    assert_eq!(state.blocks.len(), 4);
    assert_eq!(left.active_window_id, src.active_window_id);
    assert_eq!(right.active_window_id, dst.active_window_id);
    if case == "replacement" {
        assert!(result.is_err());
        assert!(right.find_block("different").is_some());
        assert!(!state.blocks[&key("d", "different")].lock().unwrap().explicit_unread);
        assert!(state.blocks[&key("s", "root")].lock().unwrap().explicit_unread);
        return;
    }
    let child = state.blocks[&key("d", "job")].lock().unwrap();
    assert!(child.other_size_owner);
    assert_eq!(child.explicit_unread, case != "read");
    drop(child);
    assert!(!state.blocks.contains_key(&key("s", "job")));
    assert_eq!(state.subagents.entries[0].session_id, "d");
    if case == "selection" {
        assert!(result.unwrap_err().contains("selection changed"));
        assert!(state.blocks[&key("d", "root")].lock().unwrap().explicit_unread);
    } else if matches!(case, "partial" | "another client" | "refused") {
        let message = result.unwrap_err();
        assert!(message.contains("1 of 2") && message.contains("both sessions"), "{message}");
        if case == "partial" {
            assert!(state.blocks[&key("s", "root")].lock().unwrap().explicit_unread);
            assert!(!state.blocks.contains_key(&key("d", "root")));
        } else {
            assert!(!state.blocks[&key("d", "root")].lock().unwrap().explicit_unread);
        }
    } else {
        let value = result.unwrap();
        assert_eq!(value, json!({"session_id":"d","window_id":"top","revision":12,"to_revision":22}));
        assert!(state.blocks[&key("d", "root")].lock().unwrap().explicit_unread);
    }
}

#[test]
fn an_interrupted_group_move_rechecks_both_sessions_and_only_credits_sent_tabs() {
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture("hub::workspace_dispatch::transfer_checks::an_interrupted_group_move_rechecks_both_sessions_and_only_credits_sent_tabs") else {
        return;
    };
    for case in ["replacement", "another client", "partial", "missing field", "complete", "removed", "reconnected", "wrong view", "read", "selection", "refused"] {
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(4), run(&hub, case)).await.unwrap();
        });
    }
}

fn announce(pane: &mut BlockRuntime, seq: u64, second: u32, pid: u32, message: &str) -> bool {
    let change = StatusUpdate::parse(
        "program_status_changed",
        &json!({
            "id":"build", "reason":"report", "record":{
                "state":"error", "updated_at":format!("2026-12-28T07:00:{second:02}Z"),
                "owner":{"pid":pid,"name":"test"}, "msg":message
            }
        }),
    )
    .unwrap();
    apply_program_status(pane, seq, change, crate::settings::Notices::default()).is_some()
}

fn verify_reports(pane: &mut BlockRuntime) {
    assert!(!announce(pane, 3, 10, 7, "During"), "Replaying the transferred report raised a second alert");
    assert_eq!(pane.agent_activity, AgentActivity::Error);
    assert_eq!(pane.program_statuses[0].msg.as_deref(), Some("During"));
    assert!(!pane.unread);
    assert!(announce(pane, 4, 11, 7, "During"), "A fresh timestamp must count");
    assert!(announce(pane, 5, 11, 8, "During"), "A new owner must count");
    assert!(announce(pane, 6, 11, 8, "Updated"), "New content must count");
    assert!(announce(pane, 7, 10, 7, "During"), "The initial guard must expire");
}

#[test]
fn a_transferred_report_arriving_before_its_first_snapshot_does_not_alert_twice() {
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture("hub::workspace_dispatch::transfer_checks::a_transferred_report_arriving_before_its_first_snapshot_does_not_alert_twice") else {
        return;
    };
    for case in ["rejected report", "cancelled report", "reconnected report", "report", "late", "first time", "first owner", "first message", "first removal", "first snapshot"] {
        hub.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(4), run(&hub, case)).await.unwrap();
        });
    }
}
