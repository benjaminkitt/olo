use super::*;

#[test]
fn names_in_the_same_folder_keep_their_spaces() {
    assert_eq!(preview::resolve("two words ", "/work tree", None).unwrap(), "/work tree/two words ");
    assert_eq!(preview::resolve("~/a/./b", "/other", Some("/home/me")).unwrap(), "/home/me/a/b");
    assert!(preview::resolve("relative", "", None).is_err());
    assert!(preview::resolve("/a\u{85}b", "", None).is_err());
}

#[test]
fn quick_look_and_tracker_read_the_same_file_above_a_directory_link() {
    let root = crate::test_dir::new("rex-link-parent-");
    let folder = root.path();
    std::fs::create_dir_all(folder.join("home/inbox")).unwrap();
    std::os::unix::fs::symlink("home/inbox", folder.join("desk")).unwrap();
    std::fs::write(folder.join("home/note"), b"from the linked folder").unwrap();
    std::fs::write(folder.join("note"), b"unrelated sibling").unwrap();
    let preview = preview::resolve("desk/../note", folder.to_str().unwrap(), None).unwrap();
    assert_eq!(std::fs::read(&preview).unwrap(), b"from the linked folder");
    let tracker = olo_kit_base::tracker::RexPath::new("dev-box", &preview);
    assert_eq!(std::fs::read(&tracker.path).unwrap(), b"from the linked folder");
}

#[test]
fn a_provider_is_not_a_shell_and_a_relay_is_not_local() {
    let b = BlockInfo { creator_name: "com.superlogical.fs".into(), ui: vec!["terminal".into()], ..Default::default() };
    assert!(!terminal(&b));
    assert!(!attaches(&b, None));
    assert!(!serves(Some("one"), "two"));
    assert!(!serves(None, "two"));
    assert!(serves(Some("one"), "one"));
    assert!(serves(None, ""));
}

pub(crate) fn install(hub: &RexHub, ctrl: ControlClient) -> BlockKey {
    let key = BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: "B".into() };
    let info = BlockInfo { block_id: "B".into(), creator_name: TERMINAL.into(), flavor: format!("{TERMINAL}.shell"), ..Default::default() };
    let layer = olo_rex_client::LayerView { layer_id: "L".into(), kind: "tiled".into(), blocks: vec![info], ..Default::default() };
    let view = SessionView { session_id: "S".into(), windows: vec![olo_rex_client::WindowView { window_id: "W".into(), layers: vec![layer], ..Default::default() }], ..Default::default() };
    let mut h = HostRuntime::test_connected("work", HashMap::from([("S".into(), view)]));
    h.control = Some(ctrl);
    h.endpoint = Some(RexEndpoint::Unix(PathBuf::new()));
    let mut st = hub.state.lock().unwrap();
    let block = BlockRuntime::new(80, 24, &st.active_theme());
    st.hosts.insert("work".into(), h);
    st.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
    key
}

#[test]
fn a_provider_becoming_unavailable_stops_work_and_preserves_the_pane() {
    use tokio::sync::oneshot;
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (old, _earlier) = hub.test_requests_at(Some(75)).await;
        let (current, _requests) = hub.test_requests_at(Some(75)).await;
        let key = install(&hub, current.clone());
        let pane = hub.file_pane(&key).unwrap();
        let (stream, mut closed) = oneshot::channel();
        let (transfer, mut stopped) = oneshot::channel();
        {
            let mut runtime = pane.block.lock().unwrap();
            runtime.is_terminal = true;
            runtime.input_ready = true;
            runtime.data_cancel = Some(stream);
            runtime.file_stop = Some((Uuid::new_v4(), transfer));
        }
        let change = |availability: Value| {
            olo_rex_client::ControlEvent::parse(
                "session_event",
                json!({
                    "session_id":"S","event":{"type":"block_availability_changed","payload":{"block_id":"B","availability":availability}}
                }),
            )
        };
        let starting = json!({"state":"starting","reason":"provider_starting","message":"Waiting for the test provider"});
        Box::pin(hub.inner.handle_control_event("work", &old, &pane.endpoint, 1, change(starting.clone()))).await;
        pane.check().unwrap();
        assert!(matches!(closed.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty)));

        Box::pin(hub.inner.handle_control_event("work", &current, &pane.endpoint, 2, change(starting))).await;
        assert!(matches!(closed.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
        assert!(matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
        assert!(pane.check().is_err());
        Box::pin(hub.inner.handle_control_event("work", &old, &pane.endpoint, 3, change(Value::Null))).await;
        assert_eq!(hub.file_pane(&key).err().as_deref(), Some("Waiting for the test provider"));
        let state = hub.state.lock().unwrap();
        let (window, layer, _) = state.hosts["work"].sessions["S"].find_block("B").unwrap();
        assert_eq!(window.window_id, "W");
        assert_eq!(layer.layer_id, "L");
        assert!(Arc::ptr_eq(&state.blocks[&key], &pane.block));
        let runtime = pane.block.lock().unwrap();
        assert!(!runtime.input_ready && !runtime.is_terminal);
    });
}

#[test]
fn directory_listings_use_the_original_pane_and_reject_a_late_answer() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (control, mut peer) = hub.test_requests().await;
        let key = install(&hub, control);
        let pane = hub.file_pane(&key).unwrap();
        let query = pane.directory("/my files".into(), "rep".into(), PathAction::Insert);
        let response = async {
            let (request, reply) = peer.recv().await.unwrap();
            assert_eq!(request["method"], "com.superlogical.terminal.list_dir");
            assert_eq!(request["payload"]["block_id"], "B");
            assert_eq!(request["payload"]["session_id"], "S");
            assert_eq!(request["payload"]["args"], json!({"path":"/my files","prefix":"rep","files":true}));
            reply
                .send(json!({"status":"ok","path":"/my files","entries":[
                    {"name":"Report.txt","file":true}, {"name":"repo","symlink":true}, {"name":"rep/escape"}
                ]}))
                .unwrap();
        };
        let (got, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(query, response) }).await.unwrap();
        let got = got.unwrap();
        assert_eq!(got.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["repo", "Report.txt"]);
        let query = pane.directory(String::new(), String::new(), PathAction::Change);
        let response = async {
            let (request, reply) = peer.recv().await.unwrap();
            assert_eq!(request["payload"]["args"]["files"], false);
            let (replacement, _new) = hub.test_requests().await;
            hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(replacement);
            reply.send(json!({"status":"ok","path":"/wrong host"})).unwrap();
        };
        let (got, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(query, response) }).await.unwrap();
        assert_eq!(got.err().unwrap(), CHANGED);
    });
}

#[test]
fn the_path_picker_can_retry_a_refused_or_truncated_folder_with_a_longer_prefix() {
    async fn list(pane: &Pane, peer: &mut Requests, prefix: &str, payload: Value) -> Result<Directory, String> {
        let query = pane.directory("/work".into(), prefix.into(), PathAction::Insert);
        let response = async {
            let (request, reply) = peer.recv().await.unwrap();
            assert_eq!(request["method"], "com.superlogical.terminal.list_dir");
            assert_eq!(request["payload"]["args"], json!({"path":"/work","prefix":prefix,"files":true}));
            reply.send(payload).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(query, response) }).await.unwrap().0
    }

    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut peer) = hub.test_requests().await;
        let key = install(&hub, ctrl);
        let pane = hub.file_pane(&key).unwrap();
        for (status, path, problem) in [
            ("missing", "/work", "The folder no longer exists."),
            ("not_dir", "/work", "Choose a folder."),
            ("denied", "/work", "You don’t have permission to read that folder."),
            ("unknown", "/work", "The host returned an invalid folder listing."),
            ("ok", "relative", "The host returned an invalid folder listing."),
        ] {
            let reply = json!({"status":status,"path":path,"entries":[{"name":"Report"}]});
            assert_eq!(list(&pane, &mut peer, "r", reply).await.err().unwrap(), problem);
        }
        let mut entries = (0..=2000).map(|n| json!({"name":format!("R{n}")})).collect::<Vec<_>>();
        let reply = json!({"status":"ok","path":"/work","entries":entries});
        assert_eq!(list(&pane, &mut peer, "r", reply).await.err().unwrap(), "The host returned too many entries. Narrow the name prefix.");
        entries.pop();
        let reply = json!({"status":"ok","path":"/work","entries":entries,"truncated":true});
        let page = list(&pane, &mut peer, "r", reply).await.unwrap();
        assert!(page.truncated && page.entries.len() == 2000);

        let reply = json!({"status":"ok","path":"/work","entries":[
            {"name":"Report","file":true},{"name":"R12"},{"name":"rep/link"}
        ]});
        let page = list(&pane, &mut peer, "rep", reply).await.unwrap();
        assert!(!page.truncated);
        assert_eq!(page.entries.len(), 1);
        assert!(page.entries[0].file && page.entries[0].name == "Report");
        assert!(peer.try_recv().is_err());
    });
}

#[test]
fn receiving_a_directory_without_a_size_does_not_report_completion() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (control, _peer) = hub.test_requests().await;
        let key = install(&hub, control);
        let pane = hub.file_pane(&key).unwrap();
        pane.transfer(async {
            for (done, total) in [(0, 0), (4096, 0), (8192, 0), (512, 2048), (2048, 2048)] {
                pane.progress("Downloading…".into(), done, total);
                let block = pane.block.lock().unwrap();
                let progress = block.upload_progress.as_ref().unwrap();
                assert_eq!((progress.done, progress.total), (done, total));
            }
            Ok(())
        })
        .await
        .unwrap();
        assert!(pane.block.lock().unwrap().upload_progress.is_none());
    });
}

#[test]
fn stop_is_specific_to_a_transfer_and_removing_a_pane_cancels_a_blocked_read() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (control, _peer) = hub.test_requests().await;
        let key = install(&hub, control);
        let pane = hub.file_pane(&key).unwrap();
        let wait = || {
            pane.transfer(async {
                pane.progress("Reading…".into(), 1, 2);
                std::future::pending::<Result<(), String>>().await
            })
        };
        let mut pending = Box::pin(wait());
        tokio::select! {
            biased;
            _ = &mut pending => panic!("read ended early"),
            _ = tokio::task::yield_now() => {}
        }
        let id = pane.block.lock().unwrap().upload_progress.as_ref().unwrap().id;
        hub.stop_transfer(&key, id);
        assert!(pending.await.is_err());
        assert!(pane.block.lock().unwrap().upload_progress.is_none());
        let mut pending = Box::pin(wait());
        tokio::select! {
            biased;
            _ = &mut pending => panic!("read ended early"),
            _ = tokio::task::yield_now() => {}
        }
        hub.stop_transfer(&key, id);
        assert!(pane.block.lock().unwrap().file_stop.is_some());
        hub.state.lock().unwrap().retain_blocks(|_| false);
        assert!(tokio::time::timeout(Duration::from_secs(1), pending).await.unwrap().is_err());
        assert!(pane.check().is_err());
    });
}

#[test]
fn a_current_pane_reports_the_missing_link_grant() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut peer) = hub.test_requests().await;
        let key = install(&hub, ctrl);
        let mut policy = crate::settings::HostBridgePolicy::remote_default();
        policy.allow_ui_remote_control = true;
        hub.state.lock().unwrap().settings.host_policies.insert("work".into(), policy);
        let pane = hub.file_pane(&key).unwrap().for_command(true).unwrap();
        let uri = "rex-studio-test://paper/42";
        assert_eq!(pane.url(uri).err().as_deref(), Some("This host can’t open links on this desktop."));
        let (replacement, _next) = hub.test_requests().await;
        hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(replacement);
        assert_eq!(pane.url(uri).err().as_deref(), Some(CHANGED));
        assert!(peer.try_recv().is_err());
    });
}

#[test]
fn revoking_either_grant_before_confirmation_prevents_the_download() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut peer) = hub.test_requests().await;
        let key = install(&hub, ctrl);
        let grant = |ui, links| {
            let mut state = hub.state.lock().unwrap();
            let mut policy = state.settings.policy_for_host("work", false);
            policy.allow_ui_remote_control = ui;
            policy.allow_open_url = links;
            state.settings.host_policies.insert("work".into(), policy);
        };
        for (ui, links) in [(true, false), (false, true)] {
            grant(true, true);
            let pane = hub.file_pane(&key).unwrap().for_command(true).unwrap();
            let request = pane.url("file:///tmp/a%20file").unwrap();
            assert!(request.question().unwrap().contains("a file"));
            grant(ui, links);
            assert!(request.open().await.is_err());
        }
        assert!(peer.try_recv().is_err());
    });
}

#[test]
fn a_refused_upload_leaves_the_shell_empty_and_allows_an_explicit_retry() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("First note");
    let second = dir.path().join("Next note");
    std::fs::write(&first, b"one").unwrap();
    std::fs::write(&second, b"two").unwrap();
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut peer) = hub.test_requests().await;
        let key = install(&hub, ctrl);
        let pane = hub.file_pane(&key).unwrap();
        pane.block.lock().unwrap().input_ready = true;
        for (files, status, reason) in [(vec![first.clone()], 403, "Uploads disabled"), (vec![first.clone(), second.clone()], 507, "No space for this file")] {
            let count = files.len();
            let upload = Box::pin(pane.insert_files(files));
            let server = async {
                let (request, reply) = peer.recv().await.unwrap();
                assert_eq!(request["method"], "com.superlogical.terminal.process");
                reply.send(json!({})).unwrap();
                let (request, reply) = peer.recv().await.unwrap();
                assert_eq!(request["method"], "com.superlogical.terminal.upload_begin");
                let payload = &request["payload"];
                assert_eq!(payload["session_id"], "S");
                assert_eq!(payload["block_id"], "B");
                let args = &payload["args"];
                assert_eq!(args["name"], "First note");
                assert_eq!(args["size"], 3);
                if count == 1 {
                    assert!(args.get("batch").is_none());
                } else {
                    assert_eq!(args["count"], 2);
                    assert_eq!(args["index"], 0);
                    assert!(args["batch"].is_string());
                }
                assert!(pane.block.lock().unwrap().upload_progress.is_some());
                reply.send(json!({"$test_rpc_error":{"code":"refused","status":status,"message":reason}})).unwrap();
            };
            let (result, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(upload, server) }).await.unwrap();
            let error = result.unwrap_err();
            assert!(error.contains(reason) && error.contains(&status.to_string()), "{error}");
            assert!(peer.try_recv().is_err());
            let block = pane.block.lock().unwrap();
            assert!(block.file_stop.is_none() && block.upload_progress.is_none());
        }
        assert_eq!(std::fs::read(first).unwrap(), b"one");
        assert_eq!(std::fs::read(second).unwrap(), b"two");
    });
}

#[test]
fn cancelling_while_checking_the_program_does_not_reserve_an_upload() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first file");
    let second = dir.path().join("second file");
    std::fs::write(&first, b"one").unwrap();
    std::fs::write(&second, b"two").unwrap();
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut peer) = hub.test_requests().await;
        let key = install(&hub, ctrl);
        let mut pane = hub.file_pane(&key).unwrap();
        pane.block.lock().unwrap().input_ready = true;
        let (permit, submission) = crate::ui::automation::Permit::test(Instant::now() + Duration::from_secs(30));
        permit.waiting().unwrap();
        pane.permit = permit;
        let user = pane.insert_files(vec![first, second]);
        let server = async {
            let (req, reply) = peer.recv().await.unwrap();
            assert_eq!(req["method"], "com.superlogical.terminal.process");
            submission.cancel();
            reply.send(json!({})).unwrap();
        };
        let (result, _) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(user, server) }).await.unwrap();
        assert_eq!(result.unwrap_err(), "The caller disconnected.");
        assert!(peer.try_recv().is_err());
        let block = pane.block.lock().unwrap();
        assert!(block.file_stop.is_none() && block.upload_progress.is_none());
    });
}

type Requests = tokio::sync::mpsc::UnboundedReceiver<(Value, oneshot::Sender<Value>)>;

pub(super) async fn browser(hub: &RexHub, host: &str) -> (Pane, Requests) {
    let (ctrl, mut requests) = hub.test_requests_at(Some(75)).await;
    let catalog = async {
        let (call, reply) = requests.recv().await.unwrap();
        assert_eq!(call["method"], "block_creator.list");
        reply
            .send(json!({"creators":[{
                "name":"com.superlogical.fs",
                "flavors":[{"flavor":"com.superlogical.fs.browser","ui":["terminal"]}],
                "api":{"methods":{"drag":{},"drop":{}}}
            },{
                "name":"com.superlogical.terminal",
                "flavors":[{"flavor":"com.superlogical.terminal.shell","ui":["terminal"]}],
                "api":{"methods":{"input_mode":{},"set_theme":{},"resize":{}}}
            }]}))
            .unwrap();
    };
    let (result, _) = tokio::join!(ctrl.block_creator_list(), catalog);
    result.unwrap();
    // Distinct connections can have the same session, block and file names.
    let key = BlockKey { host_key: host.into(), session_id: "S".into(), block_id: "B".into() };
    let info =
        BlockInfo { block_id: "B".into(), creator_name: "com.superlogical.fs".into(), flavor: "com.superlogical.fs.browser".into(), drag: true, drop: vec!["file".into()], ..Default::default() };
    let layer = olo_rex_client::LayerView { layer_id: "L".into(), kind: "tiled".into(), blocks: vec![info], ..Default::default() };
    let view = SessionView { session_id: "S".into(), windows: vec![olo_rex_client::WindowView { window_id: "W".into(), layers: vec![layer], ..Default::default() }], ..Default::default() };
    let mut connected = HostRuntime::test_connected(host, HashMap::from([("S".into(), view)]));
    connected.control = Some(ctrl);
    connected.endpoint = Some(RexEndpoint::Unix(PathBuf::new()));
    {
        let mut st = hub.state.lock().unwrap();
        let block = BlockRuntime::new(80, 24, &st.active_theme());
        st.hosts.insert(host.into(), connected);
        st.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
    }
    (hub.file_pane(&key).unwrap(), requests)
}

#[test]
fn a_browser_keeps_the_grid_that_supplied_its_drag_cells() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (pane, mut requests) = browser(&hub, "browser").await;
        {
            let mut block = pane.block.lock().unwrap();
            block.creator_name.clone_from(&pane.info.creator_name);
            block.inline(InlineApc::Resize { cols: 85, rows: 27, cell_width_px: 9, cell_height_px: 16, owner: None }, None).unwrap();
            assert!(!block.can_resize_for_view());
        }
        assert!(pane.ctrl.supports("com.superlogical.terminal.input_mode"));
        assert!(!hub.resize_block(&pane.key, 70, 19, 8, 14));
        let (send, theme) = tokio::sync::watch::channel(Arc::new(TerminalTheme::default()));
        drop(send);
        let report = RexHubInner::tell_colours(&pane.ctrl, &pane.key, &pane.block, theme);
        tokio::time::timeout(Duration::from_secs(1), report).await.unwrap();
        tokio::select! {
            () = ask_the_host(&pane.block, &pane.ctrl, &pane.key, &hub.notify) => {}
            _ = requests.recv() => panic!("the browser was asked for terminal input mode"),
        }
        assert!(requests.try_recv().is_err());
        let mut block = pane.block.lock().unwrap();
        assert_eq!(block.terminal.size(), (85, 27));
        assert_eq!(block.geometry, Some((85, 27, 9, 16)));
        assert!(block.size.wanted.is_none());
        block.creator_name.clear();
        assert!(block.can_resize_for_view(), "legacy shell without a creator name");
        block.creator_name = TERMINAL.into();
        assert!(block.can_resize_for_view());
        block.other_size_owner = true;
        assert!(!block.can_resize_for_view());
    });
}

#[test]
fn a_cross_host_drop_keeps_source_paths_private_and_stops_from_either_pane() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let work = async {
            let (source, mut left) = browser(&hub, "source").await;
            let (target, mut right) = browser(&hub, "target").await;
            for case in ["invalid request", "stop source", "stop target", "source closed"] {
                let prepare = async {
                    let (call, reply) = left.recv().await.unwrap();
                    assert_eq!(call["method"], "com.superlogical.fs.drag");
                    assert_eq!(call["payload"]["args"]["at"], json!({"x":2,"y":3}));
                    reply.send(json!({"items":[{"kind":"file","name":"May.txt","size":5,"path":"/source/May.txt","ref":"drag:source"}]})).unwrap();
                };
                let (drag, _) = tokio::join!(source.begin_drag((2, 3)), prepare);
                let response = async {
                    let (call, reply) = right.recv().await.unwrap();
                    assert_eq!(call["method"], "com.superlogical.fs.drop");
                    assert_eq!(call["payload"]["args"], json!({"items":[{"kind":"file","name":"May.txt","size":5}],"at":{"x":8,"y":1}}));
                    match case {
                        "invalid request" => reply.send(json!({"send":[{"item":1,"ref":"drop:missing"}]})).unwrap(),
                        "source closed" => hub.state.lock().unwrap().retain_blocks(|k| k != &source.key),
                        _ => {
                            let pane = if case == "stop source" { &source } else { &target };
                            hub.stop_transfer(&pane.key, pane.job_id().unwrap());
                        }
                    }
                };
                let (result, _) = tokio::join!(target.drop_from(source.clone(), drag.unwrap(), (8, 1)), response);
                let reason = if case == "invalid request" { "The pane requested an invalid set of files." } else { "Transfer canceled." };
                assert_eq!(result.unwrap_err(), reason);
                assert!(left.try_recv().is_err() && right.try_recv().is_err());
                assert!(source.job_id().is_none() && target.job_id().is_none());
            }
        };
        tokio::time::timeout(Duration::from_secs(5), Box::pin(work)).await.unwrap();
    });
}

#[test]
fn an_internal_drag_needs_the_compositor_copy_and_the_same_live_panes() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let work = async {
            for case in ["cancelled", "expired", "target changed", "accepted"] {
                let (source, mut left) = browser(&hub, "source").await;
                let (target, mut right) = browser(&hub, "target").await;
                let offer = async {
                    let (_, reply) = left.recv().await.unwrap();
                    reply.send(json!({"items":[{"kind":"file","name":"note.txt","size":2,"data":"T0s="}]})).unwrap();
                };
                let (drag, _) = tokio::join!(source.begin_drag((1, 1)), offer);
                let (put, items) = oneshot::channel();
                assert!(put.send(drag).is_ok());
                let (copy, confirmed) = oneshot::channel();
                let until = if case == "expired" { Instant::now() } else { Instant::now() + Duration::from_secs(15) };
                let handoff = target.receive_drag(source.clone(), items, confirmed, until, (2, 4));
                let peer = async {
                    match case {
                        "cancelled" => drop(copy),
                        "expired" => {
                            let _ = copy.send(());
                        }
                        "target changed" => {
                            let (other, _later) = hub.test_requests_at(Some(75)).await;
                            hub.state.lock().unwrap().hosts.get_mut("target").unwrap().control = Some(other);
                            let _ = copy.send(());
                        }
                        _ => {
                            assert!(right.try_recv().is_err());
                            copy.send(()).unwrap();
                        }
                    }
                    let (call, answer) = right.recv().await.unwrap();
                    assert_eq!(case, "accepted", "an unconfirmed handoff sent {}", call["method"]);
                    assert_eq!(call["method"], "com.superlogical.fs.drop");
                    assert_eq!(call["payload"]["args"]["at"], json!({"x":2,"y":4}));
                    answer.send(json!({})).unwrap();
                    std::future::pending::<()>().await;
                };
                let result = tokio::select! {
                    biased;
                    result = handoff => result,
                    () = peer => unreachable!(),
                };
                match case {
                    "cancelled" => assert_eq!(result.unwrap_err(), "Transfer canceled."),
                    "expired" => assert_eq!(result.unwrap_err(), "This drag has expired. Drag the files again."),
                    "target changed" => assert_eq!(result.unwrap_err(), CHANGED),
                    _ => result.unwrap(),
                }
                assert!(left.try_recv().is_err() && right.try_recv().is_err());
                assert!(source.job_id().is_none() && target.job_id().is_none());
            }
        };
        tokio::time::timeout(Duration::from_secs(5), Box::pin(work)).await.unwrap();
    });
}
