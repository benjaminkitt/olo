use super::*;

fn session(id: &str, block: &str) -> SessionView {
    serde_json::from_value(json!({
        "revision":1, "session_id":id, "label":"Same label",
        "windows":[{"window_id":"W", "label":"Fix it & reply", "layers":[{"kind":"tiled","layer_id":"L",
            "blocks":[{"creator_name":"com.superlogical.terminal","block_id":block}]}]}]
    }))
    .unwrap()
}

fn install(hub: &RexHub, east: &ControlClient, west: &ControlClient) {
    let mut st = hub.state.lock().unwrap();
    for (key, ctrl, sid) in [("east", east, "one"), ("west", west, "two")] {
        let mut host = HostRuntime::test_connected(key, [(sid.into(), session(sid, "block:same"))].into());
        host.label = "Lab".into();
        host.control = Some(ctrl.clone());
        st.hosts.insert(key.into(), host);
        let mut pane = BlockRuntime::new(80, 24, &TerminalTheme::default());
        pane.process = Some(TerminalProcessSnapshot { foreground: Some(olo_rex_client::ProcessInfo { pid: 23, name: "claude".into(), ..Default::default() }), ..Default::default() });
        st.blocks.insert(BlockKey { host_key: key.into(), session_id: sid.into(), block_id: "block:same".into() }, Arc::new(Mutex::new(pane)));
    }
    let east = st.hosts.get_mut("east").unwrap();
    east.sessions.insert("other".into(), session("other", "block:second"));
    east.session_summaries.push(SessionSummary { session_id: "empty".into(), label: "No windows".into() });
    st.settings.host_policies.entry("east".into()).or_default().allow_ui_remote_control = true;
}

fn request(id: &str, target: Option<&str>) -> ClientPerformRequested {
    let mut req = ClientPerformRequested {
        call_id: id.into(),
        action: if target.is_some() { "olo.tell" } else { "olo.targets" }.into(),
        block_id: Some("block:same".into()),
        session_id: Some("one".into()),
        args: Some(match target {
            Some(target) => json!({"target":target, "text":"Checked once", "wait":0, "json":true}),
            None => json!({"json":true}),
        }),
        ..Default::default()
    };
    req.requester.principal.kind = "peer".into();
    req.requester.principal.pid = Some(420);
    req
}

fn sender(req: &ServiceRequest) -> BridgeResponse {
    assert_eq!(req.host, "east");
    assert_eq!(req.op, "tell-origin");
    assert_eq!(req.args, json!({"pid":420}));
    BridgeResponse { ok: true, data: Some(json!({"verified":true,"desktop":"inherit","reply":true,"name":"Ben's agent"})), ..Default::default() }
}

#[test]
fn connected_agent_targets_and_replies_use_the_host_and_the_whole_pane_id() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (east, mut local_requests) = hub.test_requests().await;
        let (west, mut remote_requests) = hub.test_requests().await;
        install(&hub, &east, &west);
        let (idle, mut idle_requests) = hub.test_requests().await;
        let mut empty = HostRuntime::test_connected("quiet", HashMap::new());
        empty.control = Some(idle);
        hub.state.lock().unwrap().hosts.insert("quiet".into(), empty);
        let capture = |req: &ClientPerformRequested| Delivery::receive(&mut hub.state.lock().unwrap(), "east", &east, req);
        let list = capture(&request("list", None)).unwrap().unwrap();
        let answer = list.send(&hub.state, |req| std::future::ready(sender(&req))).await;
        let result: Value = serde_json::from_str(answer.stdout.as_deref().unwrap()).unwrap();
        assert!(local_requests.try_recv().is_err() && remote_requests.try_recv().is_err());
        assert!(idle_requests.try_recv().is_err());
        assert_eq!(result["hosts"][2]["host"], "id:quiet");
        assert_eq!(result["hosts"][2]["sessions"], json!([]));
        assert_eq!(result["hosts"][0]["host"], "id:east");
        assert_eq!(result["hosts"][0]["sessions"][0]["label"], "No windows");
        assert_eq!(result["hosts"][0]["sessions"][0]["agents"], json!([]));
        let reference = result["hosts"][1]["sessions"][0]["agents"][0]["reference"].as_str().unwrap();
        assert_eq!(reference, "rex-agent://id%3Awest/block:same?name=Fix%20it%20%26%20reply");
        for (id, address) in [("ambiguous", "rex-agent://Lab/block:same"), ("unknown", "rex-agent://west/block:same"), ("missing", "rex-agent://id%3Awest/block:absent")] {
            let call = capture(&request(id, Some(address))).unwrap().unwrap();
            let result = call.send(&hub.state, |req| std::future::ready(sender(&req))).await;
            assert!(!result.ok);
            assert!(remote_requests.try_recv().is_err() && idle_requests.try_recv().is_err());
        }
        let mut forged = request("forged", Some(reference));
        forged.args.as_mut().unwrap()["session"] = json!("one");
        assert!(capture(&forged).unwrap().is_err());
        let req = request("cross", Some(reference));
        let delivery = capture(&req).unwrap().unwrap();
        assert!(capture(&req).is_none(), "a replay cannot deliver twice");
        let mut told = Vec::new();
        let send = delivery.send(&hub.state, |request| {
            if request.op == "tell-origin" {
                return std::future::ready(sender(&request));
            }
            told.push(request);
            std::future::ready(BridgeResponse { ok: true, ..Default::default() })
        });
        let inspect = async {
            let (call, reply) = tokio::time::timeout(Duration::from_secs(3), remote_requests.recv()).await.unwrap().unwrap();
            assert_eq!(call["method"], "com.superlogical.terminal.process");
            assert_eq!(call["payload"]["session_id"], "two");
            assert_eq!(call["payload"]["block_id"], "block:same");
            reply.send(json!({"child":{"name":"sh","pid":11},"foreground":{"name":"claude","pid":23}})).unwrap();
        };
        let (answer, ()) = tokio::join!(send, inspect);
        assert!(answer.ok, "{answer:?}");
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].host, "west");
        assert_eq!(told[0].op, "tell-routed");
        assert_eq!(told[0].args["from"], "rex-agent://id%3Aeast/block:same?name=Ben%27s%20agent");
        assert_eq!(told[0].args["session"], "two");
        assert_eq!(told[0].args["message"]["text"], "Checked once");
        assert!(local_requests.try_recv().is_err());
    });
}

#[test]
fn agent_targets_keep_sessions_but_skip_ambiguous_panes_on_each_host() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (east, mut local) = hub.test_requests().await;
        let (west, mut remote) = hub.test_requests().await;
        install(&hub, &east, &west);
        let list = async |id: &str| {
            let call = Delivery::receive(&mut hub.state.lock().unwrap(), "east", &east, &request(id, None)).unwrap().unwrap();
            let answer = call.send(&hub.state, |req| std::future::ready(sender(&req))).await;
            serde_json::from_str::<Value>(answer.stdout.as_deref().unwrap()).unwrap()
        };
        // Both hosts use the same pane ID, agent name and host label.
        let original = list("before").await;
        let east_agents = &original["hosts"][0]["sessions"][1]["agents"];
        assert_eq!(east_agents.as_array().unwrap().len(), 1);
        assert_eq!(original["hosts"][1]["sessions"][0]["agents"].as_array().unwrap().len(), 1);
        assert_ne!(east_agents[0]["reference"], original["hosts"][1]["sessions"][0]["agents"][0]["reference"]);
        for program in ["bash", "claude"] {
            {
                let mut state = hub.state.lock().unwrap();
                state.hosts.get_mut("west").unwrap().sessions.insert("three".into(), session("three", "same"));
                let mut pane = BlockRuntime::new(80, 24, &TerminalTheme::default());
                pane.process = Some(TerminalProcessSnapshot { foreground: Some(olo_rex_client::ProcessInfo { pid: 42, name: program.into(), ..Default::default() }), ..Default::default() });
                let key = BlockKey { host_key: "west".into(), session_id: "three".into(), block_id: "same".into() };
                state.blocks.insert(key, Arc::new(Mutex::new(pane)));
            }
            let answer = list(program).await;
            assert_eq!(&answer["hosts"][0]["sessions"][1]["agents"], east_agents);
            let sessions = answer["hosts"][1]["sessions"].as_array().unwrap();
            assert_eq!(sessions.len(), 2);
            assert!(sessions.iter().all(|s| s["agents"] == json!([])), "an ambiguous address was listed beside {program}");
        }
        assert!(local.try_recv().is_err() && remote.try_recv().is_err());
    });
}

#[test]
fn a_bridge_message_never_follows_a_replacement_or_a_revoked_grant() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (east, mut local) = hub.test_requests().await;
        let (west, mut remote) = hub.test_requests().await;
        install(&hub, &east, &west);
        let target = Some("rex-agent://id%3Awest/block:same");
        let capture = |id: &str, to: Option<&str>| Delivery::receive(&mut hub.state.lock().unwrap(), "east", &east, &request(id, to)).unwrap();
        let denied = capture("restricted", target)
            .unwrap()
            .send(&hub.state, |req| {
                let mut response = sender(&req);
                response.data.as_mut().unwrap()["desktop"] = json!("none");
                std::future::ready(response)
            })
            .await;
        assert!(!denied.ok);
        let grant = |enabled| hub.state.lock().unwrap().settings.host_policies.get_mut("east").unwrap().allow_ui_remote_control = enabled;
        let revoked = capture("revoke", target)
            .unwrap()
            .send(&hub.state, |req| {
                grant(false);
                std::future::ready(sender(&req))
            })
            .await;
        assert!(!revoked.ok);
        assert!(capture("deny-list", None).is_err());
        assert!(capture("deny-write", target).is_err());
        let same = capture("same-server", Some("rex-agent://id%3Aeast/block:second")).unwrap();
        let send = same.send(&hub.state, |req| {
            if req.op == "tell-origin" {
                return std::future::ready(sender(&req));
            }
            assert_eq!(req.host, "east");
            assert_eq!(req.args["session"], "other");
            std::future::ready(BridgeResponse { ok: true, ..Default::default() })
        });
        let inspect = async {
            let (call, reply) = tokio::time::timeout(Duration::from_secs(3), local.recv()).await.unwrap().unwrap();
            assert_eq!(call["payload"]["session_id"], "other");
            reply.send(json!({"foreground":{"name":"codex","pid":31}})).unwrap();
        };
        assert!(tokio::join!(send, inspect).0.ok);
        grant(true);
        let moved = capture("move", target).unwrap();
        {
            let mut state = hub.state.lock().unwrap();
            let host = state.hosts.get_mut("west").unwrap();
            host.sessions.remove("two");
            host.sessions.insert("new".into(), session("new", "block:same"));
        }
        let no_send = |_: ServiceRequest| -> std::future::Ready<BridgeResponse> { panic!("asked a stale service") };
        assert!(!moved.send(&hub.state, no_send).await.ok);
        let pending = capture("disconnect", target).unwrap();
        hub.state.lock().unwrap().hosts.get_mut("west").unwrap().control = None;
        assert!(!pending.send(&hub.state, no_send).await.ok);
        let offline = capture("offline", target).unwrap().send(&hub.state, |r| std::future::ready(sender(&r))).await;
        assert!(!offline.ok && remote.try_recv().is_err());
    });
}

#[test]
fn a_bridged_message_stays_with_the_coding_program_the_desktop_saw() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (east, _local) = hub.test_requests().await;
        let (west, mut remote) = hub.test_requests().await;
        install(&hub, &east, &west);
        let reference = Some("rex-agent://id%3Awest/block:same");
        for (agent, expected) in [("codex", false), ("claude", true)] {
            let message = request(agent, reference);
            let delivery = Delivery::receive(&mut hub.state.lock().unwrap(), "east", &east, &message).unwrap().unwrap();
            let mut sent = Vec::new();
            let send = delivery.send(&hub.state, |req| {
                if req.op == "tell-origin" {
                    return std::future::ready(sender(&req));
                }
                sent.push(req.args);
                std::future::ready(BridgeResponse { ok: true, ..Default::default() })
            });
            let inspect = async {
                let (_, reply) = tokio::time::timeout(Duration::from_secs(3), remote.recv()).await.unwrap().unwrap();
                reply.send(json!({"foreground":{"name":agent,"pid":23}})).unwrap();
            };
            let (answer, ()) = tokio::join!(send, inspect);
            assert_eq!((answer.ok, sent.len()), (expected, usize::from(expected)), "{agent}");
            if expected {
                assert_eq!(sent[0]["program"], "claude");
            }
        }
    });
}

#[test]
fn a_bridge_message_cannot_reach_a_new_child_while_verifying_the_sender() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (east, _local) = hub.test_requests().await;
        let (west, mut remote) = hub.test_requests().await;
        install(&hub, &east, &west);
        let key = BlockKey { host_key: "west".into(), session_id: "two".into(), block_id: "block:same".into() };
        let pane = hub.state.lock().unwrap().blocks[&key].clone();
        let child = |pid| {
            pane.lock().unwrap().process = Some(TerminalProcessSnapshot { child: Some(olo_rex_client::ProcessInfo { pid, name: "claude".into(), ..Default::default() }), ..Default::default() });
        };
        child(23);
        let message = request("child", Some("rex-agent://id%3Awest/block:same"));
        let delivery = Delivery::receive(&mut hub.state.lock().unwrap(), "east", &east, &message).unwrap().unwrap();
        // The replacement is a coding agent too. A fresh process query
        // alone would accept it and type the previous agent's message.
        let receiver = tokio::spawn(async move {
            if let Some((_, reply)) = remote.recv().await {
                let _ = reply.send(json!({"child":{"name":"claude","pid":24}}));
            }
        });
        let mut verified = false;
        let response = delivery.send(&hub.state, |req| {
            assert_ne!(req.op, "tell-routed", "the replacement must not receive the message");
            let answer = sender(&req);
            child(24);
            verified = true;
            std::future::ready(answer)
        });
        let result = tokio::time::timeout(Duration::from_secs(3), response).await.unwrap();
        receiver.abort();
        assert!(verified && !result.ok);
    });
}

#[test]
fn an_old_agents_service_reports_which_host_needs_an_update_without_retrying() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (east, _local) = hub.test_requests().await;
        let (west, mut remote) = hub.test_requests().await;
        install(&hub, &east, &west);
        let receiver = tokio::spawn(async move {
            while let Some((_, reply)) = remote.recv().await {
                let _ = reply.send(json!({"foreground":{"name":"claude","pid":23}}));
            }
        });
        for (old, place) in [("tell-origin","sending host"), ("tell-routed","receiving host")] {
            let req = request(old,Some("rex-agent://id%3Awest/block:same"));
            let delivery = Delivery::receive(&mut hub.state.lock().unwrap(), "east", &east, &req).unwrap().unwrap();
            let mut calls = Vec::new();
            let send = delivery.send(&hub.state, |r| {
                calls.push(r.op);
                std::future::ready(if r.op == old {
                    BridgeResponse { data:Some(json!({"code":2})), ..BridgeResponse::err(format!("olo agent: unknown command `{old}`\nusage: olo agent ...\n")) }
                } else {
                    sender(&r)
                })
            });
            let result = tokio::time::timeout(Duration::from_secs(3), send).await.unwrap();
            assert_eq!(calls, if old == "tell-origin" {vec![old]} else {vec!["tell-origin",old]});
            assert!(!result.ok);
            let why = result.stderr.unwrap().to_lowercase();
            assert!(why.contains("update") && why.contains(place), "{why}");
            assert_eq!(result.data.unwrap()["code"],69);
        }
        receiver.abort();
    });
}
