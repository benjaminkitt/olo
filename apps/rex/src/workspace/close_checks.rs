//! No real programs. Drive the approved scope through the same queue as the UI.
use super::*;

impl HostRuntime {
    /// Keep a live queue without running a worker. A cancelled question
    /// must leave it empty.
    pub(crate) fn test_close_queue(&mut self) -> impl Fn() -> bool + use<> {
        let (send, queue) = tokio::sync::mpsc::unbounded_channel();
        self.window_tx = Some(send);
        move || queue.is_empty()
    }
}

fn tab(id: &str, panes: &[&str]) -> Value {
    let blocks: Vec<_> = panes.iter().map(|pane| json!({"block_id":pane,"creator_name":"fixture","owner":"kept"})).collect();
    let tree = panes
        .iter()
        .skip(1)
        .fold(json!({"block_id":panes[0]}), |before, id| json!({"split":{"split_id":format!("split-{id}"),"direction":"horizontal","ratio":0.5,"before":before,"after":{"block_id":id}}}));
    json!({"window_id":id,"focused_block_id":panes[0],"layers":[{"kind":"tiled","layer_id":id,"layout":tree,"blocks":blocks}]})
}

fn snapshot(tabs: bool, closed: usize, added: bool) -> SessionView {
    let mut siblings = ["a", "b"][closed..].to_vec();
    if added {
        siblings.push("new");
    }
    let windows = if tabs {
        let mut windows = vec![tab("keep", &["k"])];
        if closed == 0 {
            windows.push(tab("parent", &["a"]));
        }
        if closed < 2 {
            windows.push(tab("child", &siblings[1 - closed..]));
        }
        windows
    } else {
        siblings.insert(0, "k");
        vec![tab("keep", &siblings)]
    };
    serde_json::from_value(json!({"session_id":"s","active_window_id":"keep","revision":1 + closed + usize::from(added),"windows":windows})).unwrap()
}

async fn run(hub: &Arc<RexHub>, tabs: bool, case: &str) {
    let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
    let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
    let ep = RexEndpoint::Unix(PathBuf::new());
    let mut host = HostRuntime::test_connected("lab", HashMap::new());
    host.control = Some(ctrl.clone());
    host.window_tx = Some(tx);
    host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Test".into() });
    {
        let mut state = hub.state.lock().unwrap();
        state.hosts.insert("lab".into(), host);
        state.blocks.clear();
        state.subagents.entries.clear();
        if tabs {
            state.subagents.entries.push(
                serde_json::from_value(json!({
                    "host_key":"lab","session_id":"s","id":"held","window_id":"child","block_id":"b","parent_window_id":"parent",
                    "cli":"command","title":"Shell","model":"","effort":"","tab":true
                }))
                .unwrap(),
            );
        }
    }
    let mut server = snapshot(tabs, 0, false);
    hub.inner.ingest_session("lab", &ctrl, &ep, server.clone(), 1, &[]).await;
    let keeper = BlockKey { host_key: "lab".into(), session_id: "s".into(), block_id: "k".into() };
    let live = hub.state.lock().unwrap().blocks[&keeper].clone();
    let scope = if tabs { workspace::Close::OtherTabs } else { workspace::Close::OtherPanes };
    let plan = workspace::Closing::capture(&server, scope, false).unwrap();
    assert_eq!(plan.panes, ["a", "b"]);
    let response = hub.workspace_edit("lab", &server, Edit::Close { plan, seconds: 60 }, None);
    let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
    let worker = job.run(&hub.inner, "lab", &ctrl, &ep);
    tokio::pin!(worker);
    let mut calls = 0;
    loop {
        let (call, reply) = tokio::select! {
            _ = &mut worker => break,
            Some(rpc) = wire.recv() => rpc,
        };
        let args = &call["payload"];
        assert_eq!(args["session_id"], "s");
        if call["method"] == "session.view" {
            reply.send(json!(server)).unwrap();
            continue;
        }
        let (method, field, ids) = if tabs { ("session.close_window", "window_id", ["parent", "child"]) } else { ("block.close", "block_id", ["a", "b"]) };
        assert_eq!(call["method"], method);
        assert!(calls < 2 && (calls == 0 || !matches!(case, "added" | "event")), "Sent another close after {case}");
        assert_eq!(args[field], ids[calls]);
        calls += 1;
        if calls == 2 && case == "incomplete" {
            reply.send(json!({})).unwrap();
            continue;
        }
        server = snapshot(tabs, calls, false);
        let mut answer = json!({"revision":server.revision});
        if !tabs {
            answer["block_id"] = args["block_id"].clone();
        }
        if case == "added" {
            server = snapshot(tabs, 1, true);
        } else if case == "event" {
            // A newer event published a pane before the previous view
            // reply arrived. A tab close would take that pane with it.
            hub.inner.ingest_session("lab", &ctrl, &ep, snapshot(tabs, 1, true), 3, &[]).await;
        }
        reply.send(answer).unwrap();
    }
    let result = response.await;
    if case == "complete" {
        assert_eq!(result.unwrap()["revision"], 3);
    } else {
        let message = result.unwrap_err();
        assert!(message.contains("1 of 2") && message.contains("Undo"), "{message}");
    }
    {
        let state = hub.state.lock().unwrap();
        let after = &state.hosts["lab"].sessions["s"];
        assert_eq!(after.active_window_id.as_deref(), Some("keep"));
        assert!(after.find_block("a").is_none());
        assert_eq!(after.find_block("b").is_some(), case != "complete");
        assert_eq!(after.find_block("new").is_some(), matches!(case, "added" | "event"));
        assert!(Arc::ptr_eq(&live, &state.blocks[&keeper]));
        assert!(wire.try_recv().is_err());
    }
    if tabs && case == "incomplete" {
        hub.state.lock().unwrap().subagents.entries.clear();
        let response = hub.workspace_edit("lab", &server, Edit::Undo, None);
        let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
        let mut restored = snapshot(true, 0, false);
        restored.revision = 3;
        restored.active_window_id = Some("parent".into());
        let peer = async {
            let (undo, reply) = wire.recv().await.unwrap();
            assert_eq!(undo["method"], "client.undo_close");
            reply.send(json!({"session_id":"s","window_id":"parent","block_id":"a"})).unwrap();
            let (attach, reply) = wire.recv().await.unwrap();
            assert_eq!(attach["method"], "session.attach");
            reply.send(json!({"client_id":"client","view":restored})).unwrap();
        };
        tokio::join!(job.run(&hub.inner, "lab", &ctrl, &ep), peer);
        assert_eq!(response.await.unwrap()["window_id"], "parent");
        let state = hub.state.lock().unwrap();
        let ids = restored.windows.iter().map(|w| w.window_id.clone()).collect();
        assert_eq!(state.tab_tree("lab", "s").root_ancestor("lab", "s", "child", &ids), "parent");
        assert!(state.subagents.entries.is_empty());
    }
}

#[test]
fn bulk_close_never_expands_its_scope_after_the_first_reply_and_keeps_partial_undo() {
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture("hub::workspace_dispatch::close_checks::bulk_close_never_expands_its_scope_after_the_first_reply_and_keeps_partial_undo") else {
        return;
    };
    for tabs in [true, false] {
        for case in ["added", "event", "incomplete", "complete"] {
            hub.rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(4), run(&hub, tabs, case)).await.unwrap();
            });
        }
    }
}

#[test]
fn balance_after_close_yields_to_a_newer_drag() {
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture("hub::workspace_dispatch::close_checks::balance_after_close_yields_to_a_newer_drag") else { return };
    hub.rt.block_on(async {
        for case in ["off", "drag", "event", "wrong-id", "replaced", "balanced", "pending"] {
            tokio::time::timeout(Duration::from_secs(4), close_middle(&hub, case)).await.unwrap();
        }
    });
}

async fn close_middle(hub: &Arc<RexHub>, case: &str) {
    const BALANCE: &str = "client.setting.interface.splits_focus.autobalance";
    crate::settings::otalk::update(|settings| settings.apply(BALANCE, &json!({"value":case != "off"}))).unwrap();
    let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
    let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
    let ep = RexEndpoint::Unix(PathBuf::new());
    let mut host = HostRuntime::test_connected("lab", HashMap::new());
    host.control = Some(ctrl.clone());
    host.endpoint = Some(ep.clone());
    host.window_tx = Some(tx);
    host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Test".into() });
    hub.state.lock().unwrap().hosts.insert("lab".into(), host);

    let layout = |closed, revision, ratio: f64| {
        let mut server = snapshot(false, closed, case == "replaced" && closed > 0);
        server.revision = revision;
        server.windows[0].layers[0].layout.as_mut().unwrap().split.as_mut().unwrap().ratio = ratio;
        server
    };
    let mut server = layout(0, 1, 2. / 3.);
    hub.inner.ingest_session("lab", &ctrl, &ep, server.clone(), 1, &[]).await;
    let plan = workspace::Closing::at(&server, None, Some("a"), false).unwrap();
    let response = hub.workspace_edit("lab", &server, Edit::Close { plan, seconds: 60 }, None);
    let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
    let worker = job.run(&hub.inner, "lab", &ctrl, &ep);
    tokio::pin!(worker);
    loop {
        let (call, reply) = tokio::select! {
            _ = &mut worker => break,
            Some(rpc) = wire.recv() => rpc,
        };
        let args = &call["payload"];
        assert_eq!(args["session_id"], "s");
        let answer = match call["method"].as_str().unwrap() {
            "session.view" => json!(server),
            "block.close" => {
                assert_eq!(server.revision, 1);
                assert_eq!(args["block_id"], "a");
                server = layout(1, 2, 2. / 3.);
                if case == "drag" {
                    server = layout(1, 3, 0.72);
                } else if case == "event" {
                    // The event reaches Rex before the older view reply.
                    hub.inner.ingest_session("lab", &ctrl, &ep, layout(1, 3, 0.72), 3, &[]).await;
                }
                json!({"revision":2,"block_id":if case == "wrong-id" { "gone" } else { "a" }})
            }
            "session.resize_pane" => {
                let ratio = match (case, server.revision) {
                    ("balanced", 2) => 0.5,
                    ("pending", 2) => {
                        // The server has not yet answered the automatic resize.
                        hub.set_split_ratio("lab", "s", "split-b", 0.71);
                        hub.set_split_ratio("lab", "s", "split-b", 0.74);
                        0.5
                    }
                    ("pending", 3) => 0.74,
                    _ => panic!("Unexpected resize during {case}"),
                };
                assert_eq!(args, &json!({"session_id":"s","before_block_id":"k","after_block_id":"b","direction":"horizontal","ratio":ratio}));
                server = layout(1, server.revision + 1, ratio);
                json!({"revision":server.revision})
            }
            _ => panic!("Unexpected request {call}"),
        };
        reply.send(answer).unwrap();
    }
    assert_eq!(response.await.unwrap()["revision"], 2);
    let state = hub.state.lock().unwrap();
    let live = &state.hosts["lab"].sessions["s"];
    assert!(live.find_block("a").is_none());
    assert_eq!(
        live.windows[0].layers[0].layout.as_ref().unwrap().split.as_ref().unwrap().ratio,
        match case {
            "balanced" => 0.5,
            "pending" => 0.74,
            "drag" | "event" => 0.72,
            _ => 2. / 3.,
        }
    );
}

#[test]
fn a_quiet_close_rechecks_the_client_process_and_reports_before_writing() {
    let name = "hub::workspace_dispatch::close_checks::a_quiet_close_rechecks_the_client_process_and_reports_before_writing";
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture(name) else { return };
    for case in ["alone", "peer", "missing", "fresh", "report", "unread", "omitted"] {
        hub.rt.block_on(async {
            let (ctrl, mut peer) = hub.test_requests_at(Some(75)).await;
            let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
            let mut server: SessionView = serde_json::from_value(json!({
                "session_id":"s","revision":3,"active_window_id":"result","windows":[tab("result",&["r"]),tab("left",&["k"])]
            }))
            .unwrap();
            let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), server.clone())]));
            host.control = Some(ctrl.clone());
            host.window_tx = Some(tx);
            let pane = Arc::new(Mutex::new(BlockRuntime::new(48, 12, &TerminalTheme::default())));
            pane.lock().unwrap().ended = true;
            {
                let mut state = hub.state.lock().unwrap();
                state.hosts.insert("lab".into(), host);
                state.blocks.insert(BlockKey { host_key: "lab".into(), session_id: "s".into(), block_id: "r".into() }, pane.clone());
            }
            let plan = workspace::Closing::capture(&server, workspace::Close::Tab, false).unwrap();
            let answer = hub.workspace_edit("lab", &server, Edit::QuietClose { plan, seconds: 37 }, None);
            if case == "unread" {
                pane.lock().unwrap().set_user_unread(true);
            }
            let HostWindowOp::Workspace(job) = queue.try_recv().unwrap() else { panic!() };
            let ep = RexEndpoint::Unix(PathBuf::new());
            let mut closed = false;
            let outcome = tokio::time::timeout(Duration::from_secs(4), async {
                let worker = job.run(&hub.inner, "lab", &ctrl, &ep);
                tokio::pin!(worker);
                loop {
                    let (request, reply) = tokio::select! {
                        _ = &mut worker => break,
                        Some(call) = peer.recv() => call,
                    };
                    let args = &request["payload"];
                    assert_eq!(args["session_id"], "s");
                    let value = match request["method"].as_str().unwrap() {
                        "session.view" => json!(server),
                        "session.list_clients" => match case {
                            "peer" => json!({"clients":[{"client_id":"fixture"},{"client_id":"second"}]}),
                            "missing" => json!({"clients":[]}),
                            _ => json!({"clients":[{"client_id":"fixture"}]}),
                        },
                        "com.superlogical.terminal.process" => {
                            assert_eq!(args["block_id"], "r");
                            if case == "fresh" { json!({"child":{"pid":9,"name":"bash"}}) } else { json!({"last_exit":{"exit_code":0}}) }
                        }
                        "com.superlogical.terminal.program_status" => {
                            assert_eq!(args["block_id"], "r");
                            match case {
                                "report" => json!({"records":[{"state":"done"}]}),
                                "omitted" => json!({}),
                                _ => json!({"records":[]}),
                            }
                        }
                        "session.close_window" => {
                            assert_eq!(case, "alone");
                            assert!(!closed);
                            assert_eq!(args["window_id"], "result");
                            assert_eq!(args["undoable_for_secs"], 37);
                            closed = true;
                            server.windows.remove(0);
                            server.active_window_id = Some("left".into());
                            server.revision += 1;
                            json!({"revision":server.revision})
                        }
                        other => panic!("Unexpected request {other}"),
                    };
                    reply.send(value).unwrap();
                }
                answer.await
            })
            .await
            .unwrap();
            assert_eq!(closed, case == "alone", "{case}: {outcome:?}");
            assert_eq!(outcome.is_ok(), closed);
        });
    }
}

#[test]
fn a_close_cannot_follow_a_reconnection_before_it_enters_the_queue() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (original, mut old_wire) = hub.test_requests_at(Some(75)).await;
        let (replacement, mut new_wire) = hub.test_requests_at(Some(31)).await;
        let view = snapshot(true, 0, false);
        for path in ["prompted", "quiet", "direct", "offline"] {
            let mut host = HostRuntime::test_connected("lab", HashMap::from([("s".into(), view.clone())]));
            host.control = (path != "offline").then(|| original.clone());
            let old_queue_empty = host.test_close_queue();
            let reviewed = host.close_control().cloned();
            assert_eq!(reviewed.is_some(), path != "offline");
            let seconds = reviewed.as_ref().map_or(0, |ctrl| workspace::Closing::retention(37, ctrl));
            let plan = workspace::Closing::capture(&view, workspace::Close::Tab, false).unwrap();

            // The replacement serves the same session and tab IDs. It
            // cannot honor the limit we reviewed on the previous server.
            let (send, mut queue) = tokio::sync::mpsc::unbounded_channel();
            host.control = Some(replacement.clone());
            host.window_tx = Some(send);
            hub.state.lock().unwrap().hosts.insert("lab".into(), host);
            let edit = if path == "quiet" { Edit::QuietClose { plan, seconds } } else { Edit::Close { plan, seconds } };
            let (approved, approval) = tokio::sync::oneshot::channel();
            let submission = if path == "direct" {
                Submission::Now(edit)
            } else {
                approved.send(edit).unwrap();
                Submission::Ask(approval)
            };
            let response = hub.workspace_close("lab", &view, reviewed.as_ref(), submission, None);
            tokio::select! {
                result = response => assert_eq!(result.unwrap_err(), "The host is disconnected.", "{path}"),
                _ = queue.recv() => panic!("{path} moved to the replacement connection"),
                _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("{path} close stalled"),
            }
            assert!(old_queue_empty() && queue.is_empty());
            assert!(old_wire.try_recv().is_err() && new_wire.try_recv().is_err());
        }
    });
}
