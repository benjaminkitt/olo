use super::*;

fn block() -> BlockRuntime {
    BlockRuntime::new(24, 6, &TerminalTheme::default())
}

#[test]
fn revocation_during_a_clipboard_read_discards_the_reply_even_after_regrant() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, _requests) = hub.test_requests().await;
        let mut host = HostRuntime::test_connected("work", HashMap::new());
        host.control = Some(ctrl.clone());
        hub.state.lock().unwrap().hosts.insert("work".into(), host);
        let allow = |state: &mut HubState, value| {
            let policy = crate::settings::HostBridgePolicy { allow_remote_control: value, ..Default::default() };
            state.hosts.get_mut("work").unwrap().client_calls.follow_policy(policy.clone());
            state.settings.host_policies.insert("work".into(), policy);
        };
        let capture = || ClipboardGrant::capture(&hub.state, "work", &ctrl, true, None);
        allow(&mut hub.state.lock().unwrap(), true);
        let first = capture().unwrap();
        let answer = first.clone().read(&hub.state, || Ok(Some(b"first".to_vec()))).await.unwrap();
        assert_eq!(answer["stdout"], "first");

        let state = hub.state.clone();
        let pending = first.clone().read(&hub.state, move || {
            let mut state = state.lock().unwrap();
            allow(&mut state, false);
            allow(&mut state, true);
            Ok(Some(b"old".to_vec()))
        });
        assert!(pending.await.is_none());
        assert!(first.read(&hub.state, || panic!("the old grant reached the clipboard again")).await.is_none());
        let fresh = capture().unwrap();
        assert!(fresh.current(&hub.state));
        let (next, _requests) = hub.test_requests().await;
        hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(next);
        assert!(!fresh.current(&hub.state));
        assert!(capture().is_none());
    });
}

#[test]
fn a_replacement_pane_does_not_inherit_a_pending_clipboard_write() {
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _requests) = hub.rt.block_on(hub.test_requests());
    let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() };
    let mut host = HostRuntime::test_connected("local", HashMap::new());
    host.is_local = true;
    host.control = Some(ctrl.clone());
    hub.state.lock().unwrap().hosts.insert("local".into(), host);
    hub.state.lock().unwrap().blocks.insert(key.clone(), Arc::new(Mutex::new(block())));
    let grant = ClipboardGrant::capture(&hub.state, "local", &ctrl, true, Some(&key)).unwrap();
    assert!(grant.current(&hub.state));
    hub.state.lock().unwrap().blocks.insert(key, Arc::new(Mutex::new(block())));
    assert!(!grant.current(&hub.state));
}

#[test]
fn the_shell_folder_reads_the_same_before_and_after_a_file_uri_report() {
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _requests) = hub.rt.block_on(hub.test_requests());
    let key = crate::hub::files::install_test_pane(&hub, ctrl);
    let state = hub.state.lock().unwrap();
    let session = &state.hosts["work"].sessions["S"];
    let uri = "file:///work/home/Term%20Project";
    let pane = &state.blocks[&key];
    pane.lock()
        .unwrap()
        .process_snapshot(RpcResult { seq: 1, payload: serde_json::from_value(json!({"home":"/work/home","foreground":{"pid":42,"name":"bash","cwd":"/work/home/Term Project"}})).unwrap() });
    for report in [false, true] {
        if report {
            pane.lock().unwrap().metadata_event(2, "pwd_changed", &json!({"pwd":uri}));
        }
        assert_eq!(session_tab_names(&state, "work", session), ["Term Project"]);
        let block = pane.lock().unwrap();
        assert_eq!(block.heading(None).0, "bash — ~/Term Project");
        assert_eq!(block.folder_label(), "/work/home/Term Project");
    }
    assert_eq!(pane.lock().unwrap().pwd, uri);
}

#[test]
fn browser_location_displays_the_path_and_keeps_the_original_file_uri() {
    let mut block = block();
    block.creator_name = "com.superlogical.fs".into();
    let uri = "file://fedora/work/Term%20Project/Caf%C3%A9%20%2520";
    block.metadata_event(11, "pwd_changed", &json!({"pwd":uri}));
    block.metadata_event(10, "pwd_changed", &json!({"pwd":"file:///old"}));
    assert_eq!(block.folder_label(), "/work/Term Project/Café %20");
    assert_eq!(block.pwd, uri);
    block.process_folder(12, "/plain/%20".into());
    assert_eq!(block.folder_label(), "/plain/%20");
    for uri in ["file:///tmp/a%0Aline", "file://host/a%2Fb", "file:///tmp/a?x", "file:///tmp/%ff", "https://example.org/"] {
        assert_eq!(reported_folder_label(uri), None, "{uri}");
    }
}

#[test]
fn a_title_set_before_connection_reaches_the_pane_without_another_osc() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (client, mut requests) = hub.test_requests_at(Some(75)).await;
        let mut pane = block();
        pane.label = "shell".into();
        pane.process_snapshot(RpcResult { seq: 0, payload: serde_json::from_value(json!({"foreground":{"pid":42,"name":"python3","cwd":"/work"}})).unwrap() });

        // The process is already running. The server sends no title_changed
        // event for its old OSC 2, only an answer to a metadata request.
        let read = Snapshot::read(&client, "project", "runner", None, false);
        tokio::pin!(read);
        let snapshot = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                tokio::select! {
                    snapshot = &mut read => break snapshot,
                    Some((call, answer)) = requests.recv() => {
                        assert_eq!(call["payload"], json!({"session_id":"project","block_id":"runner"}));
                        let reply = match call["method"].as_str().unwrap() {
                            "com.superlogical.terminal.title" => json!({"title":"Existing build","owner":{"pid":42,"name":"python3"}}),
                            _ => json!({}),
                        };
                        answer.send(reply).unwrap();
                    }
                }
            }
        })
        .await
        .expect("the terminal metadata request to finish");
        pane.metadata_snapshot(snapshot);
        assert_eq!(pane.heading(None).0, "Existing build");
    });
}

#[test]
fn a_late_reply_leaves_the_current_title_directory_and_password_prompt_alone() {
    let mut block = block();
    block.metadata_event(7, "title_changed", &json!({"title":"Shell","owner":{"name":"test","pid":123}}));
    block.metadata_event(8, "pwd_changed", &json!({"pwd":"/new"}));
    block.metadata_snapshot(Snapshot {
        title: Some(RpcResult { seq: 6, payload: serde_json::from_value(json!({"title":"Old"})).unwrap() }),
        pwd: Some(RpcResult { seq: 6, payload: serde_json::from_value(json!({"pwd":"/old"})).unwrap() }),
        ..Default::default()
    });
    block.process_folder(7, "/stale".into());
    assert_eq!(block.title, "Shell");
    assert_eq!(block.metadata.title_owner.as_ref().unwrap().pid, 123);
    assert_eq!(block.pwd, "/new");
    block.input_mode_at(12, false, true);
    assert_eq!(block.input_mode_at(11, true, true), None);
    assert!(block.password_prompt);
}

#[test]
fn only_the_current_terminal_can_replace_its_resume_record() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (current, _active) = hub.test_requests_at(Some(75)).await;
        let (retired, _old) = hub.test_requests_at(Some(75)).await;
        let key = BlockKey { host_key: "local".into(), session_id: "resume".into(), block_id: "reporter".into() };
        let pane = Arc::new(Mutex::new(block()));
        let mut host = HostRuntime::test_connected("local", HashMap::new());
        host.control = Some(current.clone());
        {
            let mut state = hub.state.lock().unwrap();
            state.hosts.insert("local".into(), host);
            state.blocks.insert(key, pane.clone());
        }

        let terminal = "com.superlogical.terminal";
        let records = json!([{"owner":{"pid":7,"name":"test"},"program":"test","reported_at":"2026-01-02","chosen":true}]);
        let event = |creator: &str, records: Value| {
            json!({"session_id":"resume","event":{"type":"block_event","payload":{
                "block_id":"reporter","creator_name":creator,"event":"program_resume_changed","payload":{"records":records}
            }}})
        };
        let registered = || pane.lock().unwrap().had_resume();
        hub.test_event_at(&current, 1, "session_event", event(terminal, records.clone())).await;
        assert!(registered());
        hub.test_event_at(&retired, 91, "session_event", event(terminal, json!([]))).await;
        assert!(registered(), "a previous connection cleared the record");
        hub.test_event_at(&current, 2, "session_event", event("other", json!([]))).await;
        assert!(registered(), "a different provider cleared the record");
        hub.test_event_at(&current, 3, "session_event", event(terminal, json!([]))).await;
        assert!(!registered());
        hub.test_event_at(&retired, 92, "session_event", event(terminal, records.clone())).await;
        assert!(!registered(), "a previous connection restored the cleared record");
        pane.lock().unwrap().creator_name = "com.superlogical.fs".into();
        hub.test_event_at(&current, 4, "session_event", event(terminal, records)).await;
        assert!(!registered(), "a file pane inherited the terminal registration");
    });
}

#[test]
fn a_registered_program_is_rechecked_only_for_its_live_owner() {
    let hub = RexHub::test_offline(|_| {});
    let key = BlockKey { host_key: "work".into(), session_id: "s".into(), block_id: "b".into() };
    let old = Arc::new(Mutex::new(block()));
    let report = json!({"owner":{"pid":7,"name":"test"},"program":"test","reported_at":"2026-01-02","chosen":true,"trusted":true});
    old.lock().unwrap().metadata_event(9, "program_resume_changed", &json!({"records":[report]}));
    let mut host = HostRuntime::test_connected("work", HashMap::new());
    host.server_status = Some(ServerStatus { instance_id: "test".into(), ..Default::default() });
    host.session_summaries.push(SessionSummary { session_id: "s".into(), label: String::new() });
    host.remember_marks(&HashMap::from([(key.clone(), old)]));
    host.check_marks();
    let mark = host.take_marks("s").unwrap().remove("b").unwrap();
    assert!(!mark.unread && mark.reporter.as_ref().is_some_and(|p| p.pid == 7 && p.name == "test"));
    assert!(host.take_marks("s").is_none());

    let replacement = |pid: u32| {
        let mut next = block();
        next.expect_resume(mark.reporter.clone());
        next.process_snapshot(RpcResult { seq: 1, payload: serde_json::from_value(json!({"foreground":{"pid":pid,"name":"test"}})).unwrap() });
        Mutex::new(next)
    };
    assert!(replacement(8).lock().unwrap().pending_reporter().is_none());
    let reused = replacement(7);
    {
        let mut pane = reused.lock().unwrap();
        pane.process.as_mut().unwrap().foreground.as_mut().unwrap().name = "different".into();
        assert!(pane.pending_reporter().is_none() && pane.resume_reporter().is_none());
    }
    let next = replacement(7);
    assert!(!next.lock().unwrap().had_resume());
    hub.rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let (ctrl, mut calls) = hub.test_requests_at(Some(75)).await;
            let (catalog, _) = tokio::join!(ctrl.block_creator_list(), async {
                let (request, answer) = calls.recv().await.unwrap();
                assert_eq!(request["method"], "block_creator.list");
                answer.send(json!({"creators":[{"name":"com.superlogical.terminal","api":{"methods":{"program_resume_records":{}}}}]})).unwrap();
            });
            catalog.unwrap();
            let cleared = replacement(7);
            let reused = replacement(7);
            let malformed = replacement(7);
            for (pane, case) in [(&next, "same"), (&cleared, "clear"), (&reused, "reused"), (&malformed, "malformed")] {
                let owner = pane.lock().unwrap().pending_reporter().unwrap();
                tokio::join!(recover_resume(&ctrl, &key, pane, owner), async {
                    let (request, answer) = calls.recv().await.unwrap();
                    assert_eq!(request["method"], "com.superlogical.terminal.program_resume_records");
                    assert_eq!(request["payload"], json!({"session_id":"s","block_id":"b"}));
                    if case == "clear" || case == "malformed" {
                        let change = if case == "clear" { json!({"records":[]}) } else { json!({"records":[{}]}) };
                        pane.lock().unwrap().metadata_event(11, "program_resume_changed", &change);
                    }
                    let name = if case == "reused" { "different" } else { "test" };
                    let current = json!({"owner":{"pid":7,"name":name},"program":"test","reported_at":"2026-01-03",
                        "chosen":true,"trusted":false,"reported_command":["ignored"],"command":["test"],"env":["FIXTURE=one"]});
                    assert!(answer.send(json!({"records":[current]})).is_ok());
                });
                let guard = pane.lock().unwrap();
                assert_eq!(guard.had_resume(), case == "same", "{case}");
                assert!(guard.metadata.expected_reporter.is_none());
                if case == "same" {
                    let restored = &guard.metadata.resume.as_ref().unwrap().payload[0];
                    assert!(!restored.trusted && restored.chosen);
                    assert!(restored.command.is_empty() && restored.reported_command.is_empty() && restored.env.is_empty());
                }
            }
            assert!(calls.try_recv().is_err());
        })
        .await
        .unwrap();
    });
}

#[test]
fn removal_clears_progress_and_replacing_resume_records_drops_the_old_list() {
    let mut block = block();
    block.metadata_event(3, "progress_report", &json!({"state":"set","progress":70}));
    assert_eq!(block.progress(), Some(("set", Some(70))));
    block.metadata_event(6, "progress_report", &json!({"state":"remove"}));
    block.metadata_event(5, "progress_report", &json!({"state":"error"}));
    assert_eq!(block.progress(), None);
    let record = json!({"owner":{"pid":1,"name":"sample"},"program":"sample","reported_at":"2026-01-02","env":["X=value"],"command":["sample"]});
    block.metadata_event(7, "program_resume_changed", &json!({"records":[record]}));
    let kept = &block.metadata.resume.as_ref().unwrap().payload[0];
    assert!(kept.env.is_empty() && kept.command.is_empty());
    block.metadata_event(8, "program_resume_changed", &json!({"records":[]}));
    assert!(block.metadata.resume.as_ref().unwrap().payload.is_empty());
}

#[test]
fn an_older_foreground_or_snapshot_cannot_revive_an_exited_process() {
    let mut block = block();
    block.input_ready = true;
    block.foreground_changed(4, &json!({"generation":7,"foreground":{"pid":3,"name":"editor","cwd":"/new"}}));
    block.foreground_changed(5, &json!({"generation":6,"foreground":{"pid":3,"name":"old","cwd":"/old"}}));
    assert_eq!(block.pwd, "/new");
    block.metadata_event(6, "child_exited", &json!({"exit_code":1,"error":"stopped"}));
    block.process_snapshot(RpcResult { seq: 5, payload: serde_json::from_value(json!({"child":{"pid":3,"name":"editor"}})).unwrap() });
    assert!(!block.input_ready);
    assert!(block.has_ended());
    let exit = block.process.as_ref().unwrap().last_exit.as_ref().unwrap();
    assert_eq!(exit.error.as_deref(), Some("stopped"));
}

#[test]
fn clipboard_offsets_count_utf8_bytes_and_preserve_the_original_id() {
    let mut text = String::new();
    let mut piece = BlobReadResponse { id: 42, data: "Ω".into(), total: 3, eof: false };
    assert_eq!(append_clipboard(&mut text, 42, 3, &piece), Some(false));
    assert_eq!(text.len(), 2);
    piece.data.clear();
    assert_eq!(append_clipboard(&mut text, 42, 3, &piece), None);
    piece.data = "a".into();
    piece.eof = true;
    assert_eq!(append_clipboard(&mut text, 12, 3, &piece), None);
    assert_eq!(append_clipboard(&mut text, 42, 4, &piece), None);
    assert_eq!(append_clipboard(&mut text, 42, 3, &piece), Some(true));
    assert_eq!(text, "Ωa");
}
