use super::*;
use crate::hub::BlockRuntime;
use olo_rex_client::{BlockInfo, ServerStatus};
use olo_rex_vt::TerminalTheme;
use olo_sync::Mutex;

type Requests = tokio::sync::mpsc::UnboundedReceiver<(Value, tokio::sync::oneshot::Sender<Value>)>;

fn selected() -> BlockKey {
    BlockKey { host_key: LOCAL.into(), session_id: "setup".into(), block_id: "base".into() }
}

fn visible(origin: crate::ui::WinId, key: &BlockKey, tab: &str) -> bool {
    origin == crate::ui::WinId(71) && key == &selected() && tab == "original"
}

fn view(shell: bool) -> SessionView {
    let (creator, flavor) = if shell { ("com.superlogical.terminal", "com.superlogical.terminal.shell") } else { ("com.superlogical.onboarding", "com.superlogical.onboarding.onboarding") };
    serde_json::from_value(json!({
        "session_id":"setup", "revision":2, "label":"My original session", "active_window_id":"original",
        "windows":[{"window_id":"original","focused_block_id":"base","layers":[{"kind":"tiled","layer_id":"main",
            "blocks":[{"block_id":"base","host_id":"home","creator_name":creator,"flavor":flavor}],
            "layout":{"block_id":"base"}
        }]}]
    }))
    .unwrap()
}

fn split(mut view: SessionView) -> SessionView {
    view.revision += 1;
    view.windows[0].focused_block_id = Some("new".into());
    let layer = &mut view.windows[0].layers[0];
    layer.blocks.push(BlockInfo {
        block_id: "new".into(),
        creator_name: "com.superlogical.terminal".into(),
        flavor: "com.superlogical.terminal.shell".into(),
        host_id: "home".into(),
        ..Default::default()
    });
    layer.layout = Some(
        serde_json::from_value(json!({"split":{
            "split_id":"middle", "direction":"horizontal", "ratio":0.5, "before":{"block_id":"base"}, "after":{"block_id":"new"}
        }}))
        .unwrap(),
    );
    view
}

fn runtime(name: &str, pid: u32) -> BlockRuntime {
    let mut block = BlockRuntime::new(40, 12, &TerminalTheme::default());
    block.data_connected = true;
    block.input_ready = true;
    block.terminal.vt_write(b"\x1b[?2004h");
    let proc = ProcessInfo { name: name.into(), pid, user_id: uid(), ..Default::default() };
    block.process = Some(TerminalProcessSnapshot { child: Some(proc.clone()), foreground: Some(proc), ..Default::default() });
    block
}

async fn setup(hub: &RexHub, shell: bool) -> Requests {
    let (control, requests) = hub.test_requests_at(Some(31)).await;
    let mut host = HostRuntime::test_connected(LOCAL, [("setup".into(), view(shell))].into());
    host.is_local = true;
    host.control = Some(control);
    host.endpoint = Some(RexEndpoint::Unix("/inert/rex".into()));
    host.server_socket = Some("/inert/rex".into());
    host.server_status = Some(ServerStatus { host_id: Some("home".into()), ..Default::default() });
    let mut st = hub.state.lock().unwrap();
    st.hosts.insert(LOCAL.into(), host);
    if shell {
        st.blocks.insert(selected(), Arc::new(Mutex::new(runtime("bash", 42))));
    }
    requests
}

fn opts() -> Value {
    json!({"shell":"none", "command":["/inert/codex"], "cwd":"/inert/migration-review", "exit":{"on_completion":false}})
}

async fn expect(requests: &mut Requests, method: &str, response: Value) -> Value {
    let (call, answer) = tokio::time::timeout(Duration::from_secs(2), requests.recv()).await.expect("expected a control message").unwrap();
    assert_eq!(call["method"], method);
    assert_eq!(call["payload"]["session_id"], "setup");
    answer.send(response).unwrap();
    call["payload"].clone()
}

#[test]
fn a_migration_offer_needs_a_shown_local_pane_and_does_not_start_an_agent() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let mut requests = setup(&hub, false).await;
        let key = selected();
        let anchor = MigrationAnchor::snapshot(&hub, &key, crate::ui::WinId(71)).unwrap();
        assert_eq!(Harness::MIGRATION, [Harness::Claude, Harness::Codex, Harness::OpenCode, Harness::Pi]);
        for unsupported in [Harness::Droid, Harness::Agy] {
            assert!(!MigrationAnchor::offers(unsupported));
            assert!(anchor.start(&hub, unsupported, Path::new("/inert"), &AtomicBool::new(false)).await.is_err());
        }
        assert!(anchor.start(&hub, Harness::Pi, Path::new("/inert"), &AtomicBool::new(true)).await.is_err());
        assert!(anchor.0.check(&hub, |_, _, _| false).is_err());
        assert!(MigrationAnchor::snapshot(&hub, &BlockKey { host_key: "peer".into(), ..key.clone() }, crate::ui::WinId(71)).is_err());
        for mismatch in 0..7 {
            let mut session = view(false);
            let window = &mut session.windows[0];
            let block = &mut window.layers[0].blocks[0];
            match mismatch {
                0 => block.host_id = "different-account".into(),
                1 => {
                    block.host_id.clear();
                    block.host = Some("relay".into());
                }
                2 => block.owner = Some("different client".into()),
                3 => block.flavor = "new.onboarding".into(),
                4 => window.focused_block_id = None,
                5 => window.layers[0].state = Some("minimized".into()),
                _ => session.active_window_id = Some("another tab".into()),
            }
            hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().sessions.insert("setup".into(), session);
            assert!(MigrationAnchor::snapshot(&hub, &key, crate::ui::WinId(71)).is_err());
            assert!(anchor.0.check(&hub, visible).is_err());
        }
        hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().sessions.insert("setup".into(), view(false));
        anchor.0.check(&hub, visible).unwrap();
        let _ = setup(&hub, false).await;
        assert!(anchor.0.check(&hub, visible).is_err());
        hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().conn_state = HostConnState::Disconnected;
        assert!(MigrationAnchor::snapshot(&hub, &key, crate::ui::WinId(71)).is_err());
        assert!(requests.try_recv().is_err());
    });
}

#[test]
fn one_approved_split_keeps_the_guide_and_pins_the_new_agent() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let mut requests = setup(&hub, false).await;
        let anchor = MigrationAnchor::snapshot(&hub, &selected(), crate::ui::WinId(71)).unwrap();
        let cancel = AtomicBool::new(false);
        let after = split(view(false));
        let (result, ()) = tokio::join!(anchor.create(&hub, Harness::Codex, opts(), &cancel, visible), async {
            expect(&mut requests, "session.view", json!(view(false))).await;
            let sent = expect(&mut requests, "session.new_split", json!({"anchor_id":"base","block_ids":["new"]})).await;
            assert_eq!(sent["anchor_id"], "base");
            assert_eq!(sent["side"], "after");
            assert_eq!(sent["direction"], "horizontal");
            assert_eq!(sent["focus"], true);
            assert_eq!(sent["layout"], json!({"block":{"flavor":"com.superlogical.terminal.shell","options":opts()}}));
            expect(&mut requests, "session.view", json!(after)).await;
        });
        let tab = result.unwrap();
        assert_eq!(tab.key.block_id, "new");
        assert_eq!(tab.window_id, "original");
        assert!(tab.agent(&hub).unwrap().is_none());
        let live = Arc::new(Mutex::new(BlockRuntime::new(40, 12, &TerminalTheme::default())));
        live.lock().unwrap().data_connected = true;
        {
            let mut state = hub.state.lock().unwrap();
            let host = state.hosts.get_mut(LOCAL).unwrap();
            assert_eq!(host.sessions["setup"].label, after.label);
            host.sessions.insert("setup".into(), after.clone());
            state.blocks.insert(tab.key.clone(), live.clone());
        }
        let review = || tab.review_pair(crate::ui::WinId(71), &selected(), &hub.state.lock().unwrap(), &after);
        // Rex announces the pane before the first stream snapshot replaces
        // the placeholder frame on that same block.
        assert_eq!(review(), Some(true));
        assert!(tab.agent(&hub).unwrap().is_none());
        *live.lock().unwrap() = runtime("codex", std::process::id());
        assert_eq!(review(), Some(true));
        let first = tab.agent(&hub).unwrap().unwrap();
        assert!(first.current(&hub));
        live.lock().unwrap().input_ready = false;
        assert!(!first.current(&hub));
        assert!(tab.agent(&hub).is_err());
        live.lock().unwrap().input_ready = true;
        assert!(first.current(&hub));
        let mut moved = after.clone();
        moved.windows[0].layers[0].blocks[1].host_id = "other account".into();
        assert!(!first.same_split(&moved));
        hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().sessions.insert("setup".into(), moved);
        assert!(!first.current(&hub));
        assert!(tab.agent(&hub).is_err());
        hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().sessions.insert("setup".into(), after);
        live.lock().unwrap().other_size_owner = true;
        assert!(!first.current(&hub));
        live.lock().unwrap().other_size_owner = false;
        assert!(first.current(&hub));
        live.lock().unwrap().process.as_mut().unwrap().foreground.as_mut().unwrap().user_id = uid().wrapping_add(1);
        assert!(tab.agent(&hub).is_err());
        // A later replacement of the ready frame is still a stream change.
        *live.lock().unwrap() = runtime("codex", std::process::id());
        assert!(!first.current(&hub));
        assert!(tab.agent(&hub).is_err());
        hub.state.lock().unwrap().blocks.insert(tab.key.clone(), Arc::new(Mutex::new(runtime("codex", std::process::id()))));
        assert!(!first.current(&hub));
        assert!(tab.agent(&hub).is_err());
        assert!(anchor.clone().create(&hub, Harness::Codex, opts(), &cancel, visible).await.is_err());
        assert!(requests.try_recv().is_err(), "No paste, Return, session rename or second split");
    });
}

#[test]
fn only_the_chosen_agent_at_its_prompt_takes_the_request() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let mut requests = setup(&hub, false).await;
        let anchor = MigrationAnchor::snapshot(&hub, &selected(), crate::ui::WinId(71)).unwrap();
        let cancel = AtomicBool::new(false);
        let after = split(view(false));
        let (result, ()) = tokio::join!(anchor.create(&hub, Harness::Pi, opts(), &cancel, visible), async {
            expect(&mut requests, "session.view", json!(view(false))).await;
            expect(&mut requests, "session.new_split", json!({"anchor_id":"base","block_ids":["new"]})).await;
            expect(&mut requests, "session.view", json!(after)).await;
        });
        let tab = result.unwrap();
        let live = Arc::new(Mutex::new(runtime("bash", std::process::id())));
        {
            let mut state = hub.state.lock().unwrap();
            state.hosts.get_mut(LOCAL).unwrap().sessions.insert("setup".into(), after);
            state.blocks.insert(tab.key.clone(), live.clone());
        }
        let front = |p: ProcessInfo| live.lock().unwrap().process.as_mut().unwrap().foreground = Some(ProcessInfo { pid: std::process::id(), user_id: uid(), ..p });
        // A shell can show any title. Only the program in front counts.
        live.lock().unwrap().title = "Pi".into();
        assert!(tab.agent(&hub).unwrap().is_none());
        front(ProcessInfo { name: "codex".into(), ..Default::default() });
        assert!(tab.agent(&hub).is_err());
        // Pi runs in Node. Its editor is there once it asks for pastes.
        front(ProcessInfo { name: "node".into(), path: Some("/usr/bin/node".into()), script: Some("/opt/pi-coding-agent/dist/cli.js".into()), ..Default::default() });
        live.lock().unwrap().terminal.vt_write(b"\x1b[?2004l");
        assert!(tab.agent(&hub).unwrap().is_none());
        live.lock().unwrap().terminal.vt_write(b"\x1b[?2004h");
        assert_eq!(tab.agent(&hub).unwrap().unwrap().harness, Harness::Pi);
    });
}

#[test]
fn a_pending_split_cannot_follow_a_replacement_block_with_the_same_id() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let mut requests = setup(&hub, false).await;
        let owner = crate::ui::WinId(71);
        let anchor = MigrationAnchor::snapshot(&hub, &selected(), owner).unwrap();
        let cancel = AtomicBool::new(false);
        let after = split(view(false));
        let (result, ()) = tokio::join!(anchor.create(&hub, Harness::Codex, opts(), &cancel, visible), async {
            expect(&mut requests, "session.view", json!(view(false))).await;
            expect(&mut requests, "session.new_split", json!({"anchor_id":"base","block_ids":["new"]})).await;
            expect(&mut requests, "session.view", json!(after)).await;
        });
        let tab = result.unwrap();
        // Receiving metadata early cannot turn a pending snapshot into a target.
        let mut pending = runtime("codex", std::process::id());
        pending.input_ready = false;
        {
            let mut state = hub.state.lock().unwrap();
            state.hosts.get_mut(LOCAL).unwrap().sessions.insert("setup".into(), after.clone());
            state.blocks.insert(tab.key.clone(), Arc::new(Mutex::new(pending)));
        }
        assert_eq!(tab.review_pair(owner, &selected(), &hub.state.lock().unwrap(), &after), Some(true));
        assert!(tab.agent(&hub).unwrap().is_none());
        hub.state.lock().unwrap().blocks.remove(&tab.key);
        assert_eq!(tab.review_pair(owner, &selected(), &hub.state.lock().unwrap(), &after), None);
        hub.state.lock().unwrap().blocks.insert(tab.key.clone(), Arc::new(Mutex::new(runtime("codex", std::process::id()))));
        assert!(tab.agent(&hub).is_err());
        assert_eq!(tab.review_pair(owner, &selected(), &hub.state.lock().unwrap(), &after), None);
        assert!(requests.try_recv().is_err());
    });
}

#[test]
fn opencode_opens_to_the_right_but_never_receives_a_paste() {
    use crate::otalk_delivery::{prefill, readiness};
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let mut requests = setup(&hub, false).await;
        let program = Harness::OpenCode;
        assert_eq!(program.name(), "OpenCode");
        assert_eq!(program.binary(), "opencode");
        assert!(program.screen().is_none());
        let why = opencode_copy_hint();
        let cancel = Arc::new(AtomicBool::new(false));
        let anchor = MigrationAnchor::snapshot(&hub, &selected(), crate::ui::WinId(71)).unwrap();
        let mut options = opts();
        options["command"] = json!([format!("/inert/{}", program.binary())]);
        let (result, ()) = tokio::join!(anchor.create(&hub, program, options.clone(), &cancel, visible), async {
            expect(&mut requests, "session.view", json!(view(false))).await;
            let sent = expect(&mut requests, "session.new_split", json!({"anchor_id":"base","block_ids":["new"]})).await;
            assert_eq!(sent["anchor_id"], "base");
            assert_eq!(sent["direction"], "horizontal");
            assert_eq!(sent["side"], "after");
            assert_eq!(sent["layout"]["block"]["options"], options);
            expect(&mut requests, "session.view", json!(split(view(false)))).await;
        });
        let tab = result.unwrap();
        assert_eq!(tab.harness, program);
        assert_eq!(tab.window_id, "original");
        assert_eq!(tab.key.block_id, "new");
        assert_eq!(tab.agent(&hub).err().as_deref(), Some(why));
        // Even a fabricated recipient must fail before inspecting terminal
        // contents or asking the host for a prompt.
        let target = LocalAgent { key: tab.key, window_id: tab.window_id, control: tab.control, harness: program, pid: 42, start_ticks: None, process: ProcessInfo::default(), split: tab.split };
        assert_eq!(readiness(&hub, &target).err().as_deref(), Some(why));
        assert_eq!(prefill(&hub, Arc::new(target), "Review key bindings", cancel).await.err().as_deref(), Some(why));
        assert!(requests.try_recv().is_err());
    });
}

#[test]
fn stale_shells_and_cancellation_stop_before_the_mutation() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        for mismatch in 0..4 {
            let mut requests = setup(&hub, true).await;
            let anchor = MigrationAnchor::snapshot(&hub, &selected(), crate::ui::WinId(71)).unwrap();
            let cancel = AtomicBool::new(false);
            let (result, ()) = tokio::join!(anchor.create(&hub, Harness::Pi, opts(), &cancel, visible), async {
                expect(&mut requests, "session.view", json!(view(true))).await;
                match mismatch {
                    0 => cancel.store(true, Ordering::Release),
                    1 => hub.state.lock().unwrap().blocks[&selected()].lock().unwrap().process.as_mut().unwrap().child.as_mut().unwrap().pid = 55,
                    2 => {
                        hub.state.lock().unwrap().blocks.insert(selected(), Arc::new(Mutex::new(runtime("bash", 42))));
                    }
                    _ => {}
                }
                let mut process = runtime("bash", 42).process.unwrap();
                if mismatch == 3 {
                    process.child.as_mut().unwrap().pid = 55;
                }
                let request = expect(&mut requests, "com.superlogical.terminal.process", json!(process)).await;
                assert_eq!(request["block_id"], "base");
            });
            assert_eq!(result.err().as_deref(), Some(if mismatch == 0 { CANCELLED } else { STALE }));
            assert!(!anchor.0.sent.load(Ordering::Acquire));
            assert!(requests.try_recv().is_err());
        }
    });
}

#[test]
fn an_ambiguous_split_receipt_never_redirects_or_retries() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        for response in [json!({}), json!({"anchor_id":"other","block_ids":["new"]}), json!({"anchor_id":"base","block_ids":["base"]}), json!({"anchor_id":"base","block_ids":["a","b"]})] {
            let mut requests = setup(&hub, false).await;
            let anchor = MigrationAnchor::snapshot(&hub, &selected(), crate::ui::WinId(71)).unwrap();
            let cancel = AtomicBool::new(false);
            let (result, ()) = tokio::join!(anchor.create(&hub, Harness::Codex, opts(), &cancel, visible), async {
                expect(&mut requests, "session.view", json!(view(false))).await;
                expect(&mut requests, "session.new_split", response).await;
            });
            assert_eq!(result.err().as_deref(), Some(CHECK));
            assert_eq!(anchor.clone().create(&hub, Harness::Codex, opts(), &cancel, visible).await.err().as_deref(), Some(CHECK));
            assert!(requests.try_recv().is_err());
        }
    });
}

impl MigrationAnchor {
    pub(crate) async fn review_fixture(hub: &RexHub) -> (BlockKey, Requests) {
        let mut incoming = setup(hub, true).await;
        let (out, requests) = tokio::sync::mpsc::unbounded_channel();
        // Painting the workspace requests ownership and resizes its shell.
        // Answer only these layout messages. All other calls keep their order.
        tokio::spawn(async move {
            while let Some((call, reply)) = incoming.recv().await {
                let payload = &call["payload"];
                let claim = call["method"] == "session.own_block" && payload == &json!({"session_id":"setup","block_ids":["base"],"mode":"request"});
                let size = call["method"] == "com.superlogical.terminal.resize" && payload["session_id"] == "setup" && payload["block_id"] == "base";
                if claim || size {
                    let _ = reply.send(json!({}));
                } else if out.send((call, reply)).is_err() {
                    return;
                }
            }
        });
        (selected(), requests)
    }

    pub(crate) async fn review_receipt(&self, hub: &RexHub, requests: &mut Requests) -> (LocalTab, SessionView) {
        let mut after = split(view(true));
        for info in &mut after.windows[0].layers[0].blocks {
            info.owner = self.0.control.client_id().map(str::to_owned);
        }
        let cancel = AtomicBool::new(false);
        let (result, ()) = tokio::join!(self.create(hub, Harness::Codex, opts(), &cancel, crate::ui::migration_target_ready), async {
            expect(requests, "session.view", json!(view(true))).await;
            expect(requests, "com.superlogical.terminal.process", json!(runtime("bash", 42).process.unwrap())).await;
            expect(requests, "session.new_split", json!({"anchor_id":"base","block_ids":["new"]})).await;
            expect(requests, "session.view", json!(after)).await;
        });
        (result.unwrap(), after)
    }
}
