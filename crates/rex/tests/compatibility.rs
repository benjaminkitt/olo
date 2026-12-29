//! Control protocol boundaries on a private, in-memory WebSocket.

use futures_util::{SinkExt, StreamExt};
use olo_rex_client::{ApiRange, BlockInfo, CONTROL_SUBPROTOCOL, CaptureArea, ClientIdentity, ControlClient, RexError, RpcResult};
use serde_json::{Value, json};
use tokio::io::{DuplexStream, duplex};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};

type Peer = WebSocketStream<DuplexStream>;

async fn read(ws: &mut Peer) -> Value {
    let message = ws.next().await.unwrap().unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

async fn answer(ws: &mut Peer, request: &Value, payload: Value) {
    let reply = json!({"type": "response", "id": request["id"], "seq": 10, "payload": payload});
    ws.send(Message::Text(reply.to_string().into())).await.unwrap();
}

async fn welcome(stream: DuplexStream, chosen: u32, maximum: u32) -> Peer {
    welcome_via(stream, chosen, maximum, None).await
}

async fn welcome_via(stream: DuplexStream, chosen: u32, maximum: u32, link: Option<&'static str>) -> Peer {
    let mut ws = accept_hdr_async(stream, move |_: &Request, mut response: Response| {
        response.headers_mut().insert("Sec-WebSocket-Protocol", CONTROL_SUBPROTOCOL.parse().unwrap());
        if let Some(version) = link {
            response.headers_mut().insert("x-olo-rex-link", version.parse().unwrap());
        }
        Ok(response)
    })
    .await
    .unwrap();
    let hello = read(&mut ws).await;
    assert_eq!(hello["type"], "hello");
    let reply = json!({
        "type": "welcome", "protocol": CONTROL_SUBPROTOCOL, "limits": {"max_message_bytes": 1048576},
        "api_min_revision": 1, "api_revision": chosen, "api_server_revision": maximum,
        "features": ["client.undo_close", "session.transfer_window"]
    });
    ws.send(Message::Text(reply.to_string().into())).await.unwrap();
    ws
}

#[tokio::test]
async fn the_link_header_selects_ordered_input_independently_of_the_server_revision() {
    // A reconnect can land on a helper that only orders input, one that
    // also reports the input mode, or a direct server connection.
    for (header, revision, ordered) in [(Some("2"), 1, true), (None, 75, false), (Some("1"), 19, true), (Some("unknown"), 19, false)] {
        let (app, server) = duplex(8192);
        let on = ControlClient::connect_with_range(app, "localhost", ClientIdentity::a_test(), None, ApiRange::pinned(revision));
        let (connection, mut peer) = tokio::join!(on, welcome_via(server, revision, 75, header));
        let (client, _events) = connection.unwrap();
        assert_eq!(client.api_revision(), revision);
        assert_eq!(client.keeps_typing_in_order(), ordered);
        assert_eq!(client.last_typed(), 0);
        if ordered {
            let write = client.send_terminal_write("s", "b", "a").unwrap();
            let key =
                olo_rex_client::KeyEvent { key: "key_g".into(), mods: "ctrl".into(), consumed_mods: "".into(), text: "".into(), unshifted_codepoint: 103, composing: false, action: "press".into() };
            let press = client.send_client_key("s", Some("b"), &key).unwrap();
            let first = read(&mut peer).await;
            let second = read(&mut peer).await;
            assert_eq!(first["method"], "com.superlogical.terminal.write");
            assert_eq!(second["method"], "client.key");
            assert!(second["payload"].get("prefix").is_none());
            assert_eq!(client.last_typed().to_string(), second["id"].as_str().unwrap());
            answer(&mut peer, &first, json!({})).await;
            answer(&mut peer, &second, json!({"handled":false})).await;
            write.await.unwrap();
            assert_eq!(press.await.unwrap().payload["handled"], false);
        } else {
            exchange(&mut peer, client.terminal_write("s", "b", "a"), json!({})).await.0.unwrap();
            assert_eq!(client.last_typed(), 0);
        }
        let last = client.last_typed();
        let (answer, wire) = exchange(&mut peer, client.session_list(), json!({"sessions":[]})).await;
        answer.unwrap();
        assert_eq!(wire["method"], "session.list");
        assert_eq!(client.last_typed(), last);
    }
}

#[tokio::test]
async fn a_listed_method_above_the_selected_revision_never_reaches_the_server() {
    let (client, server) = duplex(8192);
    let peer = tokio::spawn(async move {
        let mut ws = welcome(server, 19, 75).await;
        let mut received = Vec::new();
        loop {
            let request = read(&mut ws).await;
            let method = request["method"].as_str().unwrap();
            received.push(method.to_owned());
            let payload = match method {
                "server.version" => json!({"rex_version":"fixture","api_revision":75}),
                "help.all" => json!({"api_revision":75,"methods":{"client.undo_close":{},"session.transfer_window":{},"session.list":{},"session.new_block":{}}}),
                "session.list" => json!({"sessions":[]}),
                _ => json!({}),
            };
            answer(&mut ws, &request, payload).await;
            if method == "session.list" {
                return received;
            }
        }
    });
    let (client, _events) = ControlClient::connect(client, "localhost", ClientIdentity::a_test(), None).await.unwrap();
    assert_eq!(client.api_revision(), 19);
    assert_eq!(client.server_version().await.unwrap().payload.api_revision, 75);
    client.call_raw("help.all", None).await.unwrap();
    let undo = client.call_raw("client.undo_close", None).await;
    let transfer = client.send_raw("session.transfer_window", Some(json!({"session_id":"s","window_id":"w","to_session_id":"t"})));
    // An older server can silently ignore host and run this shell locally.
    let routed = client.call_raw("session.new_block", Some(json!({"session_id":"s","flavor":"com.superlogical.terminal.shell","host":"remote"}))).await;
    client.session_list().await.unwrap();
    assert_eq!(peer.await.unwrap(), ["server.version", "help.all", "session.list"]);
    assert!(undo.is_err() && transfer.is_err() && routed.is_err());
}

async fn connected(revision: u32) -> (ControlClient, Peer) {
    let (client, server) = duplex(8192);
    let establish = ControlClient::connect_with_range(client, "localhost", ClientIdentity::a_test(), None, ApiRange::pinned(revision));
    let (connection, ws) = tokio::join!(establish, welcome(server, revision, 75));
    (connection.unwrap().0, ws)
}

async fn exchange<T>(ws: &mut Peer, call: impl Future<Output = Result<RpcResult<T>, RexError>>, payload: Value) -> (Result<RpcResult<T>, RexError>, Value) {
    let serve = async {
        let request = read(ws).await;
        answer(ws, &request, payload).await;
        request
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), async { tokio::join!(call, serve) }).await.expect("client did not send a request")
}

#[tokio::test]
async fn early_requests_omit_unselected_fields_and_gate_bootstrap_tickets() {
    for revision in [1, 7, 8, 19] {
        let (client, mut peer) = connected(revision).await;
        let request =
            olo_rex_client::DataTicketRequest { creator_name: "com.superlogical.terminal".into(), data_ref_id: "terminal".into(), subprotocol: Some(olo_rex_client::DATA_TERMINAL_SUBPROTOCOL.into()) };
        let payload = json!({"client_id":"c","server_status":{"pid":1,"instance_id":"i"},"attach_all":{"sessions":[]}});
        let (reply, wire) = exchange(&mut peer, client.session_bootstrap("all", None, None, &[]), payload.clone()).await;
        reply.unwrap();
        assert_eq!(wire["payload"], json!({"event_scope":"all"}));
        let mut expected = json!({"event_scope":"all","preferred_session_id":"s"});
        if revision >= 8 {
            expected["data_tickets"] = json!([request]);
        }
        let (reply, wire) = exchange(&mut peer, client.session_bootstrap("all", Some("s"), None, &[request]), payload).await;
        reply.unwrap();
        assert_eq!(wire["payload"], expected);

        let (reply, wire) = exchange(&mut peer, client.session_create(None, None), json!({})).await;
        reply.unwrap();
        assert_eq!(wire["payload"], json!({"initial_windows":[{"layout":{"block":{"flavor":"com.superlogical.terminal.shell"}}}]}));
    }
}

#[tokio::test]
async fn welcome_must_be_in_both_ranges() {
    for (range, selected, maximum) in [(ApiRange::pinned(19), 20, 75), (ApiRange::pinned(31), 19, 75), (ApiRange::default(), 69, 64), (ApiRange::default(), 76, 76)] {
        let (client, server) = duplex(8192);
        let request = ControlClient::connect_with_range(client, "localhost", ClientIdentity::a_test(), None, range);
        let (connection, _) = tokio::join!(request, welcome(server, selected, maximum));
        assert!(matches!(connection, Err(RexError::Protocol(_))));
    }
}

#[tokio::test]
async fn focus_history_chooses_one_advertised_route_and_keeps_the_cursor() {
    const NEW: &str = "server.focus_history.reverse";
    const OLD: &str = "focus_history.reverse";
    for (revision, catalog, method) in [(19, vec![OLD], OLD), (64, vec![OLD, NEW], OLD), (69, vec![OLD, NEW], NEW), (75, vec![NEW], NEW), (75, vec![OLD], OLD)] {
        let (client, mut peer) = connected(revision).await;
        let methods: Vec<Value> = catalog.into_iter().map(|name| json!({"name":name})).collect();
        let (help, _) = exchange(&mut peer, client.call_raw("help.all", None), json!({"methods":methods})).await;
        help.unwrap();
        assert!(client.supports(method));
        let (answer, request) = exchange(&mut peer, client.focus_history_reverse("fixture", Some(8)), json!({"reversed":false})).await;
        assert_eq!(answer.unwrap().payload["reversed"], false);
        assert_eq!(request["method"], method, "at API {revision}");
        assert_eq!(request["payload"], json!({"session_id":"fixture","cursor":8}));
    }
    let (client, mut peer) = connected(75).await;
    let (help, _) = exchange(&mut peer, client.call_raw("help.all", None), json!({"methods":[{"name":"session.view"}]})).await;
    help.unwrap();
    assert!(matches!(client.focus_history_reverse("fixture", None).await, Err(RexError::Unavailable(_))));
}

#[tokio::test]
async fn close_intent_and_tiled_zoom_are_connection_local() {
    let ((old, mut old_peer), (new, mut new_peer)) = tokio::join!(connected(19), connected(75));
    assert!(!old.supports("client.undo_close"));
    assert!(new.supports("client.undo_close"));
    assert!(old.block_close_with_undo("s", "b", 30).await.is_err());
    let ((closed, before), (held, now)) =
        tokio::join!(exchange(&mut old_peer, old.block_close_with_undo("s", "b", 0), json!({})), exchange(&mut new_peer, new.block_close_with_undo("s", "b", 1000), json!({})),);
    closed.unwrap();
    held.unwrap();
    assert_eq!(before["payload"], json!({"session_id":"s","block_id":"b"}));
    assert_eq!(now["payload"], json!({"session_id":"s","block_id":"b","undoable_for_secs":600}));
    for rev in [20, 21, 31, 32, 33, 64, 69, 75] {
        let (client, mut ws) = connected(rev).await;
        let (closed, wire) = exchange(&mut ws, client.session_close_window_with_undo("s", None, 17), json!({"revision":7})).await;
        closed.unwrap();
        if rev < 33 {
            assert_eq!(wire["payload"], json!({"session_id":"s","undoable":true}));
        } else {
            assert_eq!(wire["payload"], json!({"session_id":"s","undoable_for_secs":17}));
        }
        let mut window = json!({"window_id":"w","zoomed_block_id":"float"});
        if rev >= 21 {
            window["tiled_zoomed_block_id"] = json!("tiled");
        }
        let view = exchange(&mut ws, client.session_view("s"), json!({"session_id":"s","revision":7,"windows":[window]})).await.0.unwrap();
        assert_eq!(view.payload.windows[0].zoomed_block_id.as_deref(), Some("float"));
        assert_eq!(view.payload.windows[0].tiled_zoomed_block_id.as_deref(), (rev >= 21).then_some("tiled"));
    }
}

#[tokio::test]
async fn creation_keys_and_destinations_are_never_ignored() {
    let (client, _peer) = connected(25).await;
    assert!(client.creation_intent("session.create", json!({})).is_err());
    let (client, mut peer) = connected(26).await;
    let intent = client.creation_intent("session.create", json!({"label":"letters"})).unwrap();
    let (r1, first) = exchange(&mut peer, client.create(&intent), json!({"session_id":"s"})).await;
    let (r2, second) = exchange(&mut peer, client.create(&intent), json!({"session_id":"s"})).await;
    assert_eq!(r1.unwrap().payload, r2.unwrap().payload);
    assert_eq!(first["payload"], second["payload"]);
    assert!(!first["payload"]["idempotency_key"].as_str().unwrap().is_empty());
    let (other, _peer) = connected(26).await;
    assert!(other.create(&intent).await.is_err());
    let payload = json!({"initial_windows":[{"layout":{"split":{"before":{"block":{"flavor":"com.superlogical.terminal.shell","host":"far"}}}}}]});
    let (client, _peer) = connected(44).await;
    assert!(matches!(client.call_raw("session.create", Some(payload.clone())).await, Err(RexError::UnsupportedRevision { required: 45, .. })));
    let (client, mut peer) = connected(45).await;
    let (created, wire) = exchange(&mut peer, client.call_raw("session.create", Some(payload.clone())), json!({"session_id":"s"})).await;
    created.unwrap();
    assert_eq!(wire["payload"], payload);
}

#[tokio::test]
async fn creation_retry_requires_the_original_server_and_principal() {
    async fn client(instance: &str, host: &str, uid: Option<u32>, account: Option<&str>) -> (ControlClient, Peer) {
        let (ctrl, mut peer) = connected(26).await;
        let status = json!({"pid":1,"instance_id":instance,"host_id":host});
        exchange(&mut peer, ctrl.server_status(), status).await.0.unwrap();
        if let Some(uid) = uid {
            let who = json!({"principal":{"kind":"unix","transport":"unix","display":"test","uid":uid},"account":account});
            exchange(&mut peer, ctrl.server_whoami(), who).await.0.unwrap();
        }
        (ctrl, peer)
    }

    async fn refuses(ctrl: &ControlClient, peer: &mut Peer, intent: &olo_rex_client::CreateIntent) {
        tokio::select! {
            result = ctrl.create(intent) => assert!(matches!(result, Err(RexError::Protocol(_)))),
            _ = read(peer) => panic!("A creation crossed to an unverified connection"),
        }
        let (result, request) = exchange(peer, ctrl.session_list(), json!({"sessions":[]})).await;
        result.unwrap();
        assert_eq!(request["method"], "session.list");
    }

    let (first, mut original) = client("one", "host", Some(1), None).await;
    let intent = first.creation_intent("session.create", json!({"label":"sample"})).unwrap();
    let response = json!({"session_id":"original"});
    let (result, sent) = exchange(&mut original, first.create(&intent), response.clone()).await;
    result.unwrap();
    let (again, mut resumed) = client("one", "host", Some(1), None).await;
    let (result, retry) = exchange(&mut resumed, again.create(&intent), response).await;
    result.unwrap();
    assert_eq!(retry["payload"], sent["payload"]);
    for (instance, host, uid, account) in
        [("one", "host", Some(2), None), ("one", "host", Some(1), Some("different")), ("two", "host", Some(1), None), ("one", "other", Some(1), None), ("one", "host", None, None)]
    {
        let (other, mut peer) = client(instance, host, uid, account).await;
        refuses(&other, &mut peer, &intent).await;
    }

    let (unknown, _peer) = client("one", "host", None, None).await;
    let early = unknown.creation_intent("session.create", json!({})).unwrap();
    refuses(&again, &mut resumed, &early).await;
}

#[tokio::test]
async fn creator_schemas_offer_only_the_options_and_metadata_the_connection_accepts() {
    for revision in [23, 24, 25, 26, 27, 28, 29, 30, 31, 37, 38] {
        let (client, mut peer) = connected(revision).await;
        let options = json!({"properties":{"port":{}, "path":{}, "ssh_agent":{}, "future":{}}});
        let records = json!({"properties":{"records":{"items":{"properties":{"owner":{}, "reported_command":{}, "source":{}, "env":{}, "program_path":{}, "future":{}}}}}});
        let catalog = json!({"creators":[
            {"name":"com.superlogical.tunnel", "flavors":[
                {"flavor":"com.superlogical.tunnel.dial","options_schema":{"properties":{"path":{}, "port":{}}}},
                {"flavor":"com.superlogical.tunnel.listen","options_schema":options}
            ],"api":{"methods":{"info":{"output_schema":{"properties":{"requested_path":{}, "ssh_agent":{}, "target":{}}}}}}},
            {"name":"com.superlogical.terminal", "flavors":[{"flavor":"com.superlogical.terminal.shell"}],
             "api":{"methods":{"program_resume_records":{"output_schema":records}}, "events":{"program_resume_changed":records}}},
            {"name":"fixture", "flavors":[{"flavor":"fixture.listen", "options_schema":options}]}
        ]});
        let (reply, _) = exchange(&mut peer, client.block_creator_list(), catalog).await;
        let list = reply.unwrap().payload;
        let cached = client.capabilities().creators().unwrap();
        for creators in [&list.creators, &cached.creators] {
            let tunnel = &creators[0];
            for flavor in &tunnel.flavors {
                let props = &flavor.options_schema.as_ref().unwrap()["properties"];
                assert!(props.get("port").is_some());
                assert_eq!(props.get("path").is_some(), revision >= 28);
            }
            let listen = &tunnel.flavors[1].options_schema.as_ref().unwrap()["properties"];
            assert_eq!(listen.get("ssh_agent").is_some(), revision >= 29);
            assert!(listen.get("future").is_some());
            let info = &tunnel.api.methods["info"]["output_schema"]["properties"];
            assert_eq!(info.get("requested_path").is_some(), revision >= 28);
            assert_eq!(info.get("ssh_agent").is_some(), revision >= 29);
            assert!(info.get("target").is_some());
            let terminal = &creators[1].api;
            assert_eq!(terminal.methods.contains_key("program_resume_records"), revision >= 24);
            assert_eq!(terminal.events.contains_key("program_resume_changed"), revision >= 24);
            if revision >= 24 {
                for schema in [&terminal.methods["program_resume_records"]["output_schema"], &terminal.events["program_resume_changed"]] {
                    let fields = &schema["properties"]["records"]["items"]["properties"];
                    assert!(fields.get("owner").is_some() && fields.get("future").is_some());
                    for (name, since) in [("reported_command", 25), ("source", 27), ("env", 31), ("program_path", 38)] {
                        assert_eq!(fields.get(name).is_some(), revision >= since, "{name} at {revision}");
                    }
                }
            }
            assert_eq!(creators[2].flavors[0].options_schema.as_ref(), Some(&options));
        }
        if revision >= 26 {
            // An intent checks a request locally. No tunnel is opened.
            for (field, value, since) in [("path", json!("/fixture"), 28), ("ssh_agent", json!(true), 29)] {
                let payload = json!({"session_id":"s", "flavor":"com.superlogical.tunnel.listen", "options":{(field):value}});
                let intent = client.creation_intent("session.new_block", payload);
                if revision >= since {
                    assert!(intent.is_ok());
                } else {
                    assert!(matches!(intent, Err(RexError::UnsupportedRevision { required, selected, .. }) if required == since && selected == revision));
                }
            }
        }
    }
}

#[tokio::test]
async fn catalogs_and_keymaps_only_offer_the_selected_protocol() {
    for revision in [19, 22, 23, 24, 30, 31, 34, 35, 46, 47, 64, 69, 75] {
        let (client, mut peer) = connected(revision).await;
        let terminal = BlockInfo { creator_name: "com.superlogical.terminal".into(), ..Default::default() };
        assert!(client.capabilities().supports_block(&terminal, "resize"));
        let catalog = json!({"creators":[
            {"name":"com.superlogical.terminal", "flavors":[{"flavor":"com.superlogical.terminal.shell","ui":["future","terminal"]}],
             "api":{"methods":{"input":{}, "program_resume_records":{}, "write":{}, "resize":{}, "set_theme":{}}}},
            {"name":"com.superlogical.fs", "flavors":[{"flavor":"com.superlogical.fs.fs"},{"flavor":"com.superlogical.fs.browser","ui":["terminal"]}],
             "api":{"methods":{"menu":{},"download_begin":{}}}}
        ]});
        let (catalog, _) = exchange(&mut peer, client.block_creator_list(), catalog).await;
        let catalog = catalog.unwrap().payload;
        assert_eq!(catalog.creators.len(), if revision < 23 { 1 } else { 2 });
        assert!(client.supports("com.superlogical.terminal.write"));
        assert_eq!(client.supports("com.superlogical.terminal.input"), revision >= 35);
        assert_eq!(client.supports("com.superlogical.terminal.program_resume_records"), revision >= 24);
        assert_eq!(client.supports("com.superlogical.fs.menu"), revision >= 75);
        assert_eq!(client.supports("session.transfer_window"), revision >= 22);
        assert_eq!(client.supports("server.pairing.open"), revision >= 30);
        let fs = BlockInfo { block_id: "b".into(), creator_name: "com.superlogical.fs".into(), flavor: "com.superlogical.fs.browser".into(), ..Default::default() };
        let caps = client.capabilities();
        assert_eq!(caps.preferred_ui(&fs, &["terminal"]).is_some(), revision >= 47);
        assert_eq!(caps.supports_block(&fs, "download_begin"), revision >= 23);
        for method in ["resize", "set_theme", "write", "com.superlogical.terminal.resize", "com.superlogical.terminal.set_theme", "com.superlogical.terminal.write"] {
            assert!(caps.supports_block(&terminal, method), "{method} on a terminal at {revision}");
            assert!(!caps.supports_block(&fs, method), "{method} on a browser at {revision}");
        }
        let keys = json!({
            "actions":[{"name":"com.superlogical.terminal.input","kind":"block"}, {"name":"com.superlogical.fs.menu","kind":"block"},
                       {"name":"my.action","no_palette":true,"keys":[{"key":"g","title":"Top","args":{"row":0}}]}],
            "bindings":[{"action":"my.action","block_type":"com.superlogical.fs","keys":["g"]}],
            "config":{"path":"fixture"}
        });
        let (result, _) = exchange(&mut peer, client.client_keymap(&[], &[], &[]), keys).await;
        let result = result.unwrap().payload;
        let actions = result.actions.unwrap();
        assert_eq!(actions.len(), 1 + usize::from(revision >= 35) + usize::from(revision >= 75));
        assert_eq!(result.bindings.len(), usize::from(revision >= 69));
        let action = actions.last().unwrap();
        assert_eq!(action.no_palette, revision >= 75);
        assert_eq!(action.keys.len(), usize::from(revision >= 69));
        if let Some(key) = action.keys.first() {
            assert_eq!(key.title.is_some(), revision < 75);
            assert_eq!(key.args.is_some(), revision >= 75);
        }
    }
}

#[tokio::test]
async fn a_replaced_provider_list_stays_unavailable_until_a_current_reply_arrives() {
    const METHOD: &str = "com.superlogical.terminal.modes";
    let (app, server) = duplex(8192);
    let connect = ControlClient::connect_with_range(app, "localhost", ClientIdentity::a_test(), None, ApiRange::pinned(75));
    let (client, mut peer) = tokio::join!(connect, welcome(server, 75, 75));
    let (client, mut events) = client.unwrap();
    let catalog = |generation: u64, state: &str| {
        json!({"generation":generation, "creators":[{
            "name":"com.superlogical.terminal","availability":{"state":state},"api":{"methods":{"modes":{}}}
        }]})
    };
    let initial = catalog(4, "ready");
    exchange(&mut peer, client.block_creator_list(), initial.clone()).await.0.unwrap();
    assert!(client.supports(METHOD));

    async fn event(ws: &mut Peer, seq: u64, kind: &str, generation: u64) {
        let frame = json!({"type":"event","seq":seq,"payload":{"type":kind,"payload":{"generation":generation}}});
        ws.send(Message::Text(frame.to_string().into())).await.unwrap();
    }
    async fn refresh(client: &ControlClient, ws: &mut Peer, seq: u64, catalog: Value) -> bool {
        let serve = async {
            let query = read(ws).await;
            assert_eq!(query["method"], "block_creator.list");
            let reply = json!({"type":"response","seq":seq,"id":query["id"],"payload":catalog});
            ws.send(Message::Text(reply.to_string().into())).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.block_creator_list(), serve);
        result.is_ok()
    }
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        event(&mut peer, 11, "block_creators_changed", 5).await;
        assert_eq!(events.recv().await.unwrap().seq, 11);
        assert!(!client.supports(METHOD));
        assert!(client.send_raw(METHOD, None).is_err());
        // The reply from before the change and a newer reply carrying an
        // older catalog are both stale. Neither may restore the method.
        assert!(!refresh(&client, &mut peer, 10, catalog(5, "ready")).await);
        assert!(!refresh(&client, &mut peer, 12, initial).await);
        assert!(!client.supports(METHOD));
        assert!(refresh(&client, &mut peer, 13, catalog(5, "starting")).await);
        assert!(!client.supports(METHOD));
        event(&mut peer, 14, "plugins_changed", 7).await;
        assert_eq!(events.recv().await.unwrap().seq, 14);
        assert!(client.capabilities().creators().is_none());
        assert!(refresh(&client, &mut peer, 15, catalog(6, "ready")).await);
        assert!(client.supports(METHOD));
        event(&mut peer, 16, "block_creators_changed", 5).await;
        assert_eq!(events.recv().await.unwrap().seq, 16);
        assert_eq!(client.capabilities().creator_generation(), 6);
        assert!(client.supports(METHOD));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_client_reply_can_pass_an_action_that_is_waiting_for_earlier_input() {
    let (client, mut peer) = connected(75).await;
    let earlier = client.send_raw("client.key", Some(json!({"session_id":"s"}))).unwrap();
    let action = client.send_raw("client.action", Some(json!({"action":"example"}))).unwrap();
    tokio::pin!(action);
    let first = read(&mut peer).await;
    let second = read(&mut peer).await;
    answer(&mut peer, &second, json!({"ordered_after":first["id"]})).await;
    exchange(&mut peer, client.client_reply_ok("prompt", json!({"text":"yes"})), json!({})).await.0.unwrap();
    assert!(futures_util::poll!(&mut action).is_pending());
    answer(&mut peer, &first, json!({"handled":true})).await;
    earlier.await.unwrap();
    action.await.unwrap();
}

#[tokio::test]
async fn area_capture_checks_the_first_and_last_byte_counts() {
    let (client, _peer) = connected(36).await;
    let area = CaptureArea::default();
    assert!(client.terminal_format_area("s", "b", "text", Some(&area)).await.is_err());
    let (client, mut peer) = connected(37).await;
    let (result, _) = exchange(&mut peer, client.terminal_format("s", "b", "text"), json!({"content":"one","total":7,"eof":true})).await;
    assert!(result.is_err());
    let answer_pages = async {
        let request = read(&mut peer).await;
        answer(&mut peer, &request, json!({"content":"ü","total":3,"id":9,"eof":false})).await;
        let request = read(&mut peer).await;
        assert_eq!(request["payload"]["args"]["offset"], 2);
        answer(&mut peer, &request, json!({"data":"a","id":9,"total":4,"eof":true})).await;
    };
    let (result, _) = tokio::join!(client.terminal_format("s", "b", "text"), answer_pages);
    assert!(result.is_err());
}

#[tokio::test]
async fn first_flight_subscribes_before_queries_and_registers_only_after_welcome() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (stream, mut peer) = duplex(8192);
    let server = async move {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(peer.read_u8().await.unwrap());
        }
        let text = std::str::from_utf8(&request).unwrap();
        let key = text.lines().find_map(|line| line.strip_prefix("Sec-WebSocket-Key: ")).unwrap();
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        let reply = format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: {CONTROL_SUBPROTOCOL}\r\n\r\n");
        peer.write_all(reply.as_bytes()).await.unwrap();
        let mut ws = WebSocketStream::from_raw_socket(peer, tungstenite::protocol::Role::Server, None).await;
        let hello = read(&mut ws).await;
        assert_eq!(hello["api_revision"], 19);
        assert_eq!(hello["api_min_revision"], 19);
        let boot = read(&mut ws).await;
        let version = read(&mut ws).await;
        assert_eq!(boot["method"], "session.bootstrap");
        assert_eq!(version["method"], "server.version");
        assert!(futures_util::poll!(ws.next()).is_pending());
        let reply = json!({
            "type":"welcome","api_revision":19,"api_server_revision":75,
            "protocol":CONTROL_SUBPROTOCOL,"limits":{"max_message_bytes":4096}
        });
        ws.send(Message::Text(reply.to_string().into())).await.unwrap();
        let registration = read(&mut ws).await;
        assert_eq!(registration["method"], "client.keymap");
        assert_eq!(registration["payload"]["actions"], json!([{"name":"save"}]));
        answer(&mut ws, &version, json!({"api_revision":75})).await;
        answer(&mut ws, &registration, json!({"config":{"path":"fixture"}})).await;
        answer(&mut ws, &boot, json!({"client_id":"active"})).await;
    };
    let client = async {
        let asks = vec![
            ("client.keymap", Some(json!({"actions":[{"name":"save","no_palette":true},{"name":"client.undo_close"}]}))),
            ("server.version", None),
            ("session.transfer_window", Some(json!({}))),
            ("session.bootstrap", Some(json!({"event_scope":"all"}))),
        ];
        let (_client, _events, results) = ControlClient::connect_asking_with_range(stream, "localhost", ClientIdentity::a_test(), None, asks, ApiRange::pinned(19)).await.unwrap();
        let mut results = results.into_iter();
        assert!(results.next().unwrap().await.unwrap().payload["config"].is_object());
        assert_eq!(results.next().unwrap().await.unwrap().payload["api_revision"], 75);
        assert!(matches!(results.next().unwrap().await, Err(RexError::UnsupportedRevision { required: 22, .. })));
        assert_eq!(results.next().unwrap().await.unwrap().payload["client_id"], "active");
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn audio_needs_the_named_flavor_and_its_negotiated_sample_format() {
    use olo_rex_client::data::{MICROPHONE, SPEAKER, SPEAKER_40};
    const MIC: &str = "com.superlogical.audio.microphone";
    const OUTPUT: &str = "com.superlogical.audio.speaker";

    for (revision, expected) in [(39, None), (40, Some(SPEAKER_40)), (41, Some(SPEAKER)), (75, Some(SPEAKER))] {
        let (client, mut peer) = connected(revision).await;
        let ticket = |protocol: &str| Some(json!({"session_id":"s","block_id":"b","data_ref_id":"audio","subprotocol":protocol}));
        assert!(client.send_raw("data.connect", ticket(SPEAKER)).is_err());
        let advertised = json!({"creators":[{"name":"com.superlogical.audio","flavors":[{"flavor":OUTPUT}],"api":{"methods":{"status":{}}}}]});
        exchange(&mut peer, client.block_creator_list(), advertised).await.0.unwrap();
        assert_eq!(client.audio_protocol(OUTPUT), expected);
        assert_eq!(client.audio_protocol(MIC), None);
        assert!(client.send_raw("data.connect", ticket(MICROPHONE)).is_err());
        assert!(client.send_raw("session.new_block", Some(json!({"session_id":"s","flavor":MIC}))).is_err());
        for format in [SPEAKER, SPEAKER_40] {
            if Some(format) == expected {
                assert!(client.send_raw("data.connect", Some(json!({"session_id":"s","block_id":"b","data_ref_id":"different","subprotocol":format}))).is_err());
                let (answer, request) = exchange(&mut peer, client.data_connect("s", "b", "audio", format), json!({"ticket":"fixture","expires_in_ms":3000})).await;
                answer.unwrap();
                assert_eq!(request["payload"]["subprotocol"], format);
            } else {
                assert!(client.send_raw("data.connect", ticket(format)).is_err());
            }
        }
    }
}
