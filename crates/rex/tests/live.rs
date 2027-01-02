//! Wire contracts against the installed server. Each test owns its socket,
//! process tree, home, and network namespace (including embedded Tailscale).
use std::{fs, path::PathBuf, time::Duration};

use olo_rex_client::*;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

#[path = "live/early.rs"]
mod early;
#[path = "live/helper.rs"]
mod helper;
#[path = "live/providers.rs"]
mod providers;
mod scratch;
use scratch::{Events, Result, Scratch};

async fn event(events: &mut Events, predicate: impl Fn(&ControlEvent) -> bool) -> Result<ControlEvent> {
    Ok(timeout(Duration::from_secs(4), async {
        while let Some(ev) = events.recv().await {
            if predicate(&ev.event) {
                return Ok(ev.event);
            }
        }
        Err("event stream closed")
    })
    .await
    .map_err(|_| "expected Rex event did not arrive")??)
}

#[tokio::test]
async fn terminal_snapshot_and_bytes_roundtrip() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, _events) = server.connect().await?;
    let ep = RexEndpoint::Unix(server.sock.clone());
    let test_file = server.dir.join("sample.txt");
    fs::write(&test_file, b"hello from olo rex download test\n")?;
    let created = ctrl.session_create(Some("it-test"), Some(json!({"shell":"none","command":["/bin/sh"],"exit":{"on_completion":false}}))).await?;
    let sid = created.payload["session_id"].as_str().unwrap().to_owned();
    let bid = created.payload["initial_windows"][0]["block_ids"][0].as_str().unwrap().to_owned();

    let boot = ctrl
        .session_bootstrap(
            "all",
            Some(&sid),
            None,
            &[DataTicketRequest { creator_name: "com.superlogical.terminal".into(), data_ref_id: "terminal".into(), subprotocol: Some(DATA_TERMINAL_SUBPROTOCOL.into()) }],
        )
        .await?;
    let ticket = boot.payload.data_tickets.as_ref().and_then(|t| t.first()).map(|t| t.ticket.clone()).expect("bootstrap data ticket");

    let (dstream, dhost) = ep.connect_stream().await?;
    let mut term_ws = TerminalDataStream::connect_hello(dstream, &dhost, &ticket).await?;
    assert_ne!(term_ws.welcome.channel_nonce, 0);

    // Receive initial GHOSTSNP snapshot and verify live bytes arrive
    let mut snap_buf = Vec::new();
    let mut got_ghostsnp = false;
    for _ in 0..10 {
        match tokio::time::timeout(std::time::Duration::from_secs(2), term_ws.next_frame()).await {
            Ok(Ok(TerminalStreamFrame::Bytes(b))) => {
                snap_buf.extend_from_slice(&b);
                if snap_buf.starts_with(b"GHOSTSNP") {
                    got_ghostsnp = true;
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(got_ghostsnp, "expected GHOSTSNP header on terminal data stream");

    // Verify rex.data.bytes.v1 download with 0-byte half-close
    let dl = ctrl.terminal_download_begin(&sid, &bid, &format!("download:{}", uuid::Uuid::new_v4()), test_file.to_str().unwrap(), None).await?;
    let dl_ticket = dl.payload.ticket.expect("download ticket");
    let mut bws = open_bytes_stream(&ep, &dl_ticket).await?;
    let mut downloaded = Vec::new();
    while let Some(chunk) = bws.read_chunk().await? {
        downloaded.extend_from_slice(&chunk);
    }
    assert_eq!(downloaded, b"hello from olo rex download test\n");

    ctrl.terminal_resize(&sid, &bid, 92, 33, Some(7), Some(16)).await?;
    ctrl.terminal_set_theme(&sid, &bid, "#ffffff", "#000000", None, &["1=ff1122".into()], "dark").await?;
    ctrl.terminal_write(&sid, &bid, "exit 7\n").await?;
    let mut demux = InlineApcDemuxer::new(term_ws.welcome.channel_nonce);
    let (mut resized, mut themed) = (false, false);
    timeout(Duration::from_secs(4), async {
        loop {
            let TerminalStreamFrame::Bytes(bytes) = term_ws.next_frame().await? else {
                return Err(RexError::Closed("expected terminal exit report".into()));
            };
            for item in demux.push(&bytes) {
                match item {
                    DemuxItem::Apc(InlineApc::Resize { cols: 92, rows: 33, cell_width_px: 7, .. }) => resized = true,
                    DemuxItem::Apc(InlineApc::Theme { scheme, .. }) if scheme.as_deref() == Some("dark") => themed = true,
                    DemuxItem::Apc(InlineApc::ChildExited { exit_code: 7 }) => return Ok(()),
                    _ => {}
                }
            }
        }
    })
    .await??;
    assert!(resized && themed);
    assert_eq!(ctrl.terminal_process(&sid, &bid).await?.payload.last_exit.unwrap().exit_code, 7);
    term_ws.close_clean().await;

    ctrl.session_destroy(&sid).await?;
    Ok(())
}

#[tokio::test]
async fn server_hosts_tailscale_and_stop() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, mut events) = server.connect().await?;
    assert_eq!(ctrl.api_revision(), ctrl.capabilities().offered.max.min(ctrl.welcome.api_server_revision));
    assert!(ctrl.client_id().is_some() && ctrl.reconnect_token().is_some());
    let boot = ctrl.session_bootstrap("all", None, Some(&[]), &[]).await?.payload;
    assert!(boot.attach_all.sessions.is_empty());
    assert_eq!(boot.server_status.tailscale.unwrap().state, "disabled");
    let version = ctrl.server_version().await?.payload;
    assert!(!version.version.is_empty());
    assert_eq!(version.api_revision, ctrl.welcome.api_server_revision);
    assert!(ctrl.server_config_reload().await?.payload["generation"].is_u64());
    event(&mut events, |e| matches!(e, ControlEvent::KeymapChanged { .. })).await?;

    let host = HostRecord { label: "Scratch".into(), endpoints: vec!["example.invalid:7000".into()], ..Default::default() };
    let put = ctrl.hosts_put(&host).await?.payload;
    let id = put["host"]["id"].as_str().unwrap();
    let list = ctrl.hosts_list().await?.payload;
    assert_eq!(list.hosts[0].id.as_deref(), Some(id));
    event(&mut events, |e| matches!(e, ControlEvent::HostsChanged{ hash } if hash == &list.hash)).await?;
    assert_eq!(ctrl.hosts_remove(id).await?.payload["removed"], true);

    assert!(matches!(ctrl.tailscale_enable(None,Some(false),Some(&["tag:audit".into()]),None).await,Err(RexError::Api(e)) if e.code=="bad_request"));
    let enabled = ctrl.tailscale_enable(Some("rex-audit"), Some(true), Some(&["tag:audit".into()]), None).await?.payload;
    assert!(matches!(enabled.state.as_str(), "starting" | "needs_login"));
    assert!(enabled.allow_tailnet_members);
    let ready = event(&mut events, |e| matches!(e, ControlEvent::TailscaleStatusChanged(s) if s.state == "needs_login")).await?;
    let ControlEvent::TailscaleStatusChanged(ready) = ready else { unreachable!() };
    assert!(ready.allow_tailnet_members);
    assert_eq!(ctrl.tailscale_login().await?.payload.state, "needs_login");
    assert_eq!(ctrl.tailscale_rename("rex-renamed").await?.payload.state, "needs_login");
    assert_eq!(ctrl.tailscale_logout().await?.payload.state, "disabled");
    assert_eq!(ctrl.tailscale_disable().await?.payload.state, "disabled");
    assert_eq!(ctrl.server_status().await?.payload.tailscale.unwrap().state, "disabled");
    ctrl.server_stop().await?;
    timeout(Duration::from_secs(3), async { while events.recv().await.is_some() {} }).await?;
    assert!(matches!(ctrl.server_status().await, Err(RexError::Closed(_))));
    Ok(())
}

#[tokio::test]
async fn workspace_layout_and_ownership() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, mut events) = server.connect().await?;
    ctrl.session_bootstrap("all", None, Some(&[]), &[]).await?;
    let (s, w, b) = server.session(&ctrl, "First").await?;
    let (other, _, _) = server.session(&ctrl, "Another").await?;
    ctrl.session_move(&other, Some(&s)).await?;
    assert_eq!(ctrl.session_list().await?.payload[0].session_id, other);
    let attached = ctrl.session_attach(&s).await?.payload;
    assert_eq!(attached.view.active_window().unwrap().window_id, w);
    ctrl.session_set_label(&s, "Renamed").await?;
    let w2 = ctrl.session_new_window(&s, Some("Two"), None).await?.payload["window_id"].as_str().unwrap().to_owned();
    ctrl.session_set_window_label(&s, &w, "One").await?;
    ctrl.session_move_window(&s, &w2, Some(&w)).await?;
    ctrl.session_focus_previous_window(&s).await?;
    ctrl.session_focus_next_window(&s).await?;

    // The anchor is in the other window. Ignoring it silently splits w2.
    let r = ctrl.session_new_split(&s, Some(&b), "down", None).await?.payload;
    assert_eq!(r["anchor_id"], b);
    let b2 = r["block_ids"][0].as_str().unwrap();
    let split_id = r["split_ids"][0].as_str().unwrap();
    ctrl.session_resize_pane(&s, split_id, 0.64).await?;
    let view = ctrl.session_view(&s).await?.payload;
    let (window, layer, _) = view.find_block(b2).unwrap();
    assert_eq!(window.window_id, w);
    let split = layer.layout.as_ref().unwrap().split.as_ref().unwrap();
    assert_eq!(split.ratio, 0.64);
    assert_eq!(split.direction, SplitDirection::Vertical);
    assert_eq!(split.after.block_id.as_deref(), Some(b2));
    ctrl.session_focus_window(&s, &w).await?;
    ctrl.session_set_block_label(&s, b2, "Split").await?;
    ctrl.session_focus_block(&s, &b).await?;
    ctrl.session_focus_direction(&s, "down").await?;
    ctrl.session_focus_previous_pane(&s).await?;
    ctrl.session_focus_next_pane(&s).await?;
    let history = ctrl.focus_history_reverse(&s, None).await?.payload;
    assert_eq!(history["reversed"], true);
    ctrl.focus_history_reverse(&s, history["cursor"].as_u64()).await?;
    ctrl.session_zoom_block(&s, Some(b2), Some(true)).await?;
    ctrl.session_zoom_block(&s, Some(b2), Some(false)).await?;
    ctrl.session_swap_blocks(&s, &b, b2).await?;
    ctrl.session_move_block(&s, b2, &b, "left").await?;
    for r in [ctrl.session_own_block(&s, &b).await?, ctrl.session_disown_block(&s, &b).await?] {
        assert_eq!(r.payload["blocks"].as_array().unwrap().len(), 1);
        assert_eq!(r.payload["blocks"][0]["block_id"], b);
    }
    let floated = ctrl.session_float_block(&s, b2, Some([0.1, 0.1, 0.6, 0.5])).await?.payload;
    let layer = ctrl.session_new_layer(&s, Some(&w), [0.1, 0.1, 0.4, 0.4], false, None).await?.payload;
    let layer_id = layer["layer_id"].as_str().unwrap();
    ctrl.session_resize_layer(&s, layer_id, [0.2, 0.2, 0.4, 0.4]).await?;
    ctrl.session_lower_layer(&s, layer_id).await?;
    ctrl.session_raise_layer(&s, layer_id).await?;
    ctrl.session_set_layer_state(&s, layer_id, "minimized", false).await?;
    let v = ctrl.session_view(&s).await?.payload;
    let l = v.find_block(layer["block_ids"][0].as_str().unwrap()).unwrap().1;
    assert_eq!((l.layer_kind(), l.layer_state()), (LayerKind::Floating, LayerState::Minimized));
    ctrl.session_close_layer(&s, layer_id).await?;
    ctrl.session_close_layer(&s, floated["layer_id"].as_str().unwrap()).await?;
    ctrl.session_close_window(&s, Some(&w2)).await?;
    ctrl.session_detach(&s).await?;
    ctrl.session_destroy(&s).await?;
    ctrl.session_destroy(&other).await?;
    let mut kinds = std::collections::BTreeSet::new();
    while let Some(e) = timeout(Duration::from_secs(3), events.recv()).await? {
        let name = match e.event {
            ControlEvent::SessionCreated(_) => "created",
            ControlEvent::SessionDestroyed { session_id } if session_id == other => break,
            ControlEvent::SessionMoved { .. } => "moved",
            ControlEvent::SessionViewChanged { revision, .. } if revision > 0 => "view",
            ControlEvent::SessionLabelChanged { label, .. } if label == "Renamed" => "label",
            ControlEvent::ActiveWindowChanged { window_id: Some(_), .. } => "active",
            ControlEvent::WindowCreated { .. } => "window created",
            ControlEvent::WindowClosed { .. } => "window closed",
            ControlEvent::WindowLabelChanged { label, .. } if label == "One" => "window label",
            ControlEvent::BlockCreated { .. } => "block created",
            ControlEvent::BlockClosed { .. } => "block closed",
            ControlEvent::BlockOwnerChanged { .. } => "owner",
            // (A client beginning to follow the session: this test's own.)
            ControlEvent::SessionClientConnected { session_id, .. } if session_id == s => "client connected",
            _ => continue,
        };
        kinds.insert(name);
    }
    assert_eq!(
        kinds,
        std::collections::BTreeSet::from([
            "created",
            "moved",
            "view",
            "label",
            "active",
            "window created",
            "window closed",
            "window label",
            "block created",
            "block closed",
            "owner",
            "client connected"
        ])
    );
    Ok(())
}

#[tokio::test]
async fn terminal_files_status_and_block_creators() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, mut events) = server.connect().await?;
    let (s, _, b) = server.session(&ctrl, "Terminal").await?;
    ctrl.session_bootstrap("all", Some(&s), None, &[]).await?;
    ctrl.terminal_resize(&s, &b, 100, 30, Some(8), Some(16)).await?;
    ctrl.terminal_set_theme(&s, &b, "#eeeeee", "#111111", Some("#eeeeee"), &["1=ff0000".into()], "dark").await?;
    assert!(ctrl.data_connect(&s, &b, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.expires_in_ms > 0);
    ctrl.terminal_reset(&s, &b).await?;
    ctrl.terminal_clear(&s, &b).await?;
    assert_eq!(ctrl.terminal_ports(&s, &b).await?.payload.status, "ok");
    assert!(ctrl.terminal_process(&s, &b).await?.payload.child.is_some());
    ctrl.terminal_input_mode(&s, &b).await?;
    // Clipboard storage and status updates run independently on the server.
    // Read each value only after its own notification.
    ctrl.terminal_write(&s, &b, "printf '\\033]52;c;YXVk\\007'\n").await?;
    let clipboard = event(&mut events, |e| matches!(e, ControlEvent::BlockEvent { block_id, name, .. } if block_id == &b && name == "clipboard_written")).await?;
    let ControlEvent::BlockEvent { payload, .. } = clipboard else { unreachable!() };
    let id = payload["id"].as_u64().expect("stored clipboard id");
    assert_eq!(ctrl.terminal_clipboard_read(&s, &b, Some(id), 0).await?.payload.data, "aud");
    let cmd = "printf 'verified\\n\\033]7501;state=working\\007'\n";
    assert_eq!(ctrl.terminal_write(&s, &b, cmd).await?.payload["bytes_written"], cmd.len());
    event(&mut events, |e| matches!(e, ControlEvent::BlockEvent { name, payload, .. } if name == "program_status_changed" && payload["record"]["state"] == "working")).await?;
    assert_eq!(ctrl.terminal_program_status(&s, &b).await?.payload[0].priority(), ProgramPriority::Working);
    let formatted = ctrl.terminal_format(&s, &b, "text").await?.payload;
    assert!(formatted.contains("verified"));
    // A smaller negotiated budget requests a prefix of this same screen and
    // follows its blob ticket. Splitting on byte offsets must preserve it.
    let mut small = ctrl.clone();
    small.max_message_bytes = 1040;
    assert_eq!(small.terminal_format(&s, &b, "text").await?.payload, formatted);
    let first: RpcResult<Value> = ctrl.call_block("com.superlogical.terminal.format", &s, &b, Some(json!({"format":"text","max_bytes":1}))).await?;
    let rest = ctrl.terminal_blob_read(&s, &b, first.payload["id"].as_u64().unwrap(), first.payload["content"].as_str().unwrap().len()).await?.payload;
    assert!(rest.eof && rest.data.contains("verified"));
    assert!(matches!(ctrl.terminal_blob_read(&s,&b,u32::MAX.into(),0).await,Err(RexError::Api(e)) if e.code=="not_found"));
    let f = server.dir.join("fixture.txt");
    fs::write(&f, "file bytes")?;
    let list = ctrl.terminal_list_dir(&s, &b, server.dir.to_str().unwrap(), Some("fixture"), true).await?.payload;
    assert_eq!(list.entries[0].name, "fixture.txt");
    assert!(list.entries[0].file);
    assert_eq!(ctrl.terminal_list_dir(&s, &b, server.dir.join("absent").to_str().unwrap(), None, true).await?.payload.status, "missing");
    let upload = ctrl.terminal_upload_begin(&s, &b, &format!("upload:{}", Uuid::new_v4()), "fixture.txt", 4, Some(("two", 0, 2))).await?.payload;
    assert!(!upload.ticket.is_empty() && upload.expires_in_ms > 0);
    for (flavor, options) in [("com.superlogical.tunnel.dial", json!({"host":"127.0.0.1","port":1})), ("com.superlogical.onboarding.onboarding", json!({}))] {
        let block = ctrl.session_new_block(&s, flavor, Some(options), Some("Detached")).await?.payload;
        let id = block["block_id"].as_str().unwrap();
        if flavor.ends_with(".dial") {
            let info = ctrl.tunnel_info(&s, id).await?.payload;
            assert_eq!(info.target.as_deref(), Some("127.0.0.1:1"));
            assert_eq!(info.connections, 0);
        } else {
            assert_eq!(ctrl.onboarding_state(&s, id).await?.payload, json!({"generation":0}));
            assert_eq!(ctrl.onboarding_set_step(&s, id, "next").await?.payload["step"], "next");
            // The valid request fits the negotiated limit. Wrapping the step in
            // a session event takes more room; Rex sends event_dropped instead.
            let overhead =
                serde_json::to_vec(&json!({"type":"request","id":"99999","method":"com.superlogical.onboarding.set_step","payload":{"session_id":s,"block_id":id,"args":{"step":""}}}))?.len();
            ctrl.onboarding_set_step(&s, id, &"a".repeat(ctrl.max_message_bytes - overhead)).await?;
            event(&mut events, |e| matches!(e, ControlEvent::EventDropped { event_type, block_id: Some(b), block_event_name, .. } if event_type == "block_event" && b == id && block_event_name.as_deref() == Some("step_changed"))).await?;
        }
        ctrl.block_close(&s, id).await?;
    }
    ctrl.session_destroy(&s).await?;
    Ok(())
}

#[tokio::test]
async fn keymap_prompt_perform_and_callback() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, mut ev) = server.connect().await?;
    ctrl.session_bootstrap("all", None, Some(&[]), &[]).await?;
    let (other, mut other_ev) = server.connect().await?;
    event(&mut ev, |e| matches!(e, ControlEvent::ClientJoined(c) if Some(c.client_id.as_str()) == other.client_id())).await?;
    other.client_set_label("Other").await?;
    event(&mut ev, |e| matches!(e, ControlEvent::ClientChanged(c) if c.info.as_ref().and_then(|i| i.label.as_deref()) == Some("Other"))).await?;
    assert_eq!(ctrl.client_list().await?.payload.len(), 2);
    let actions = [KeymapAction { name: "audit.perform".into(), kind: Some("client".into()), title: Some("Perform".into()), ..Default::default() }];
    let binding = KeymapBinding { keys: vec!["ctrl+g".into()], action: "audit.perform".into(), ..Default::default() };
    let defaults = [KeymapLayer { name: "Default".into(), bindings: vec![binding.clone()], ..Default::default() }];
    let overrides = [KeymapLayer {
        name: "Custom".into(),
        bindings: vec![KeymapBinding { keys: vec!["ctrl+b".into()], ..binding }],
        removals: vec![KeymapRemoval { keys: vec!["ctrl+g".into()], ..Default::default() }],
    }];
    let keymap = ctrl.client_keymap(&actions, &defaults, &overrides).await?.payload;
    assert!(keymap.actions.unwrap().iter().any(|a| a.name == "com.superlogical.terminal.reset"));
    assert!(keymap.bindings.iter().any(|b| b.keys == ["ctrl+b"]));
    let (s, _, b) = server.session(&ctrl, "Keys").await?;
    ctrl.session_attach(&s).await?;
    let key = KeyEvent { key: "key_g".into(), mods: "ctrl".into(), consumed_mods: "".into(), text: "".into(), unshifted_codepoint: 103, composing: false, action: "press".into() };
    ctrl.client_key(&s, Some(&b), &key, None).await?;
    let dir = server.dir.join("home/.config/rex");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("init.lua"),
        r#"
rex.action{name="queue", title="Queue", run=function() rex.client.queue("audit.perform", {value="scratch"}) end}
rex.action{name="ask", title="Audit", run=function() return rex.ui.pick{ title="Audit", items={{id="one",title="One"}} } end}
rex.action{name="lookup", title="Lookup", run=function() return rex.server("scratch").call("session.list", {}) end}
"#,
    )?;
    assert_eq!(ctrl.server_config_reload().await?.payload["diagnostics"], json!([]));
    let queued = ctrl.client_action("queue", None, "api", None, None, None, None).await?.payload.client_actions;
    assert_eq!(queued[0].action, "audit.perform");
    assert_eq!(queued[0].args.as_ref().unwrap()["value"], "scratch");
    let (result, answered) = tokio::join!(ctrl.client_action("ask", None, "api", None, None, None, None), async {
        let ControlEvent::ClientPromptRequested(p) = event(&mut ev, |e| matches!(e, ControlEvent::ClientPromptRequested(_))).await? else { unreachable!() };
        assert_eq!(p.prompt.items.unwrap()[0].id, "one");
        let ControlEvent::ClientPromptRequested(p2) = event(&mut other_ev, |e| matches!(e, ControlEvent::ClientPromptRequested(_))).await? else { unreachable!() };
        ctrl.client_reply_ok(&p.call_id, json!({"ids":["one"]})).await?;
        event(&mut other_ev, |e| matches!(e, ControlEvent::ClientPromptEnded(q) if q.call_id == p2.call_id && q.reason == "answered")).await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    });
    answered?;
    assert_eq!(result?.payload.result, Some(json!("one")));
    let servers = [("scratch".into(), "local-stub".into())];
    let (result, answered) = tokio::join!(ctrl.client_action("lookup", None, "api", None, None, Some(&servers), None), async {
        let ControlEvent::ClientCallRequested(p) = event(&mut ev, |e| matches!(e, ControlEvent::ClientCallRequested(_))).await? else { unreachable!() };
        assert_eq!(p.server, "local-stub");
        assert_eq!(p.method, "session.list");
        ctrl.client_reply_ok(&p.call_id, json!({"count":0})).await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    });
    answered?;
    assert_eq!(result?.payload.result, Some(json!({"count":0})));
    let (result, answered) = tokio::join!(other.call_raw("client.perform", Some(json!({"client_id":ctrl.client_id(),"action":"audit.perform"}))), async {
        let ControlEvent::ClientPerformRequested(p) = event(&mut ev, |e| matches!(e, ControlEvent::ClientPerformRequested(_))).await? else { unreachable!() };
        assert_eq!(Some(p.requester.client_id.as_str()), other.client_id());
        ctrl.client_reply_err(&p.call_id, "refused", "scratch").await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    });
    answered?;
    assert!(matches!(result, Err(RexError::Api(e)) if e.code == "refused" && e.status == 403));
    other.close();
    event(&mut ev, |e| matches!(e, ControlEvent::ClientLeft { client_id } if Some(client_id.as_str()) == other.client_id())).await?;
    Ok(())
}

#[tokio::test]
async fn loss_releases_every_pending_caller() -> Result {
    let Some(mut server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, mut events) = server.connect().await?;
    ctrl.client_keymap(&[KeymapAction { name: "audit.wait".into(), kind: Some("client".into()), ..Default::default() }], &[], &[]).await?;
    let asks = |c: ControlClient, id: String| tokio::spawn(async move { c.call_raw("client.perform", Some(json!({"client_id":id,"action":"audit.wait","timeout_ms":30000}))).await });
    let one = asks(ctrl.clone(), ctrl.client_id().unwrap().into());
    let two = asks(ctrl.clone(), ctrl.client_id().unwrap().into());
    event(&mut events, |e| matches!(e, ControlEvent::ClientPerformRequested(_))).await?;
    server.child.kill()?;
    timeout(Duration::from_secs(2), async {
        for task in [one, two] {
            assert!(matches!(task.await.unwrap(), Err(RexError::Closed(_))));
        }
        while events.recv().await.is_some() {}
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn glance_follows_requests_socket_and_agent_events() -> Result {
    use olo_protocol::glance::{self, Request, Requests, Timeline};
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let dir = server.dir.join("deskbar");
    fs::create_dir(&dir)?;
    let requests = glance::requests_path(&dir, "rex");
    let widget = |id| Request { widget: id, kind: "agents".into(), options: Default::default(), size: Default::default() };
    glance::write_json(&requests, &Requests { widgets: vec![widget(7)] })?;
    let socket = server.dir.join("new-listener");
    let program = std::env::var_os("OLO_REX_TEST_GLANCE").unwrap_or_else(|| env!("CARGO_BIN_EXE_olo-rex-glance").into());
    let mut child = tokio::process::Command::new(program)
        .arg("--glance")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", server.dir.join("home"))
        .env("XDG_RUNTIME_DIR", server.dir.join("run"))
        .env("XDG_STATE_HOME", server.dir.join("state"))
        .env("REX_SERVER_SOCKET", &socket)
        .env(glance::DIR_ENV, &dir)
        .kill_on_drop(true)
        .spawn()?;
    async fn wait_title(path: PathBuf, title: &str) -> Result {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(bytes) = fs::read(&path)
                    && let Ok(t) = serde_json::from_slice::<Timeline>(&bytes)
                    && t.entries.last().is_some_and(|e| e.glance.title == title)
                {
                    return;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .map_err(|_| format!("Glance did not publish {title:?} in {}", path.display()))?;
        Ok(())
    }
    wait_title(glance::content_path(&dir, 7), "Rex Server Offline").await?;
    std::os::unix::fs::symlink(&server.sock, &socket)?;
    wait_title(glance::content_path(&dir, 7), "No active sessions").await?;
    let (ctrl, _events) = server.connect().await?;
    let (s, _, b) = server.session(&ctrl, "Glance").await?;
    ctrl.session_attach(&s).await?;
    wait_title(glance::content_path(&dir, 7), "1 session").await?;
    ctrl.terminal_write(&s, &b, "printf '\\033]7501;state=blocked\\007'\n").await?;
    wait_title(glance::content_path(&dir, 7), "1 waiting").await?;
    glance::write_json(&requests, &Requests { widgets: vec![widget(8)] })?;
    wait_title(glance::content_path(&dir, 8), "1 waiting").await?;
    ctrl.server_stop().await?;
    wait_title(glance::content_path(&dir, 8), "Rex Server Offline").await?;
    glance::write_json(&requests, &Requests::default())?;
    assert!(timeout(Duration::from_secs(2), child.wait()).await??.success());
    Ok(())
}

/// What a program copies by OSC 52 is told to the clients: with its
/// text where it is short, by its number and size alone where it is
/// long, to be read a piece at a time (the app does: hub.rs,
/// `clipboard_written`).
#[tokio::test]
async fn what_a_program_copies_is_told_short_and_read_long() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, mut events) = server.connect().await?;
    let (sid, _, bid) = server.session(&ctrl, "clip").await?;
    ctrl.session_bootstrap("all", Some(&sid), None, &[]).await?;
    for len in [15usize, 300_003] {
        // (Base64 of so many "a": "YWFh" for every three; made by the shell,
        // not typed: a line typed whole is cut at 4,096 by the terminal where
        // the shell reads in its canonical mode (dash, Ubuntu's /bin/sh),
        // and 300,003 came out 3,053.)
        ctrl.terminal_write(&sid, &bid, &format!("printf '\\033]52;c;%s\\a' \"$(yes YWFh | head -n {} | tr -d '\\n')\"\n", len / 3)).await?;
        let ControlEvent::BlockEvent { payload, .. } = event(&mut events, |e| matches!(e, ControlEvent::BlockEvent { name, .. } if name == "clipboard_written")).await? else { unreachable!() };
        assert_eq!(payload["bytes"].as_u64(), Some(len as u64), "{payload}");
        let id = payload["id"].as_u64().expect("its number");
        let mut text = String::new();
        loop {
            let piece = ctrl.terminal_clipboard_read(&sid, &bid, Some(id), text.len()).await?.payload;
            assert_eq!((piece.id, piece.total), (id, len));
            text.push_str(&piece.data);
            if piece.eof {
                break;
            }
            assert!(!piece.data.is_empty());
        }
        assert!(text.len() == len && text.bytes().all(|b| b == b'a'));
        match payload.get("text").and_then(|t| t.as_str()) {
            Some(said) => assert_eq!(said, text, "what is short comes with the word of it"),
            None => assert!(len > 4096, "only what is long comes without its text: {len}"),
        }
    }
    Ok(())
}

/// What the server says of a terminal's process and input mode, and
/// when, as a command starts and ends and as a line is read: timed, to
/// know what a host's helper can go by (run by hand: `--ignored
/// --nocapture`).
/// The hello and the first requests sent in one flight with the
/// upgrade (`ControlClient::connect_asking`): the server answers them
/// all, each answer is its request's, and the connection goes on as
/// any other (its next request has the next id, events come).
#[tokio::test]
async fn the_hello_and_the_first_requests_go_in_one_flight_with_the_upgrade() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    // (A session to find, made over a connection of the plain kind.)
    let (plain, _events) = server.connect().await?;
    let (sid, _, bid) = server.session(&plain, "flight").await?;
    let tickets = [DataTicketRequest { creator_name: "com.superlogical.terminal".into(), data_ref_id: "terminal".into(), subprotocol: Some(DATA_TERMINAL_SUBPROTOCOL.into()) }];
    let asked = vec![
        ("server.status", None),
        ("server.version", None),
        ("hosts.list", None),
        ("no.such.method", None),
        ("session.bootstrap", Some(ControlClient::bootstrap_request("all", None, None, &tickets)?)),
    ];
    let stream = tokio::net::UnixStream::connect(&server.sock).await?;
    let (ctrl, mut events, answers) = ControlClient::connect_asking(stream, "localhost", ClientIdentity::a_test(), None, asked).await?;
    assert!(ctrl.client_id().is_some(), "welcomed");
    let mut answers = answers.into_iter();
    let status = answered::<ServerStatus>("server.status", answers.next().unwrap().await)?;
    assert!(status.payload.pid > 0);
    answered::<ServerVersion>("server.version", answers.next().unwrap().await)?;
    answered::<HostsListResponse>("hosts.list", answers.next().unwrap().await)?;
    assert!(matches!(answers.next().unwrap().await, Err(RexError::Api(_))), "an answer that says no is that request's, and the others' stand");
    let boot = answered::<BootstrapResponse>("session.bootstrap", answers.next().unwrap().await)?.payload;
    assert!(boot.attach_all.sessions.iter().any(|s| s.session_id == sid), "the sessions");
    let ticket = boot.data_tickets.unwrap_or_default().into_iter().find(|t| t.block_id == bid).expect("a ticket for the session's terminal").ticket;
    // The terminal's stream, opened as far as its upgrade before the
    // ticket was had, is the terminal's with it.
    let upgrade = TerminalDataStream::upgrade(tokio::net::UnixStream::connect(&server.sock).await?, "localhost").await?;
    let mut terminal = upgrade.hello(&ticket).await?;
    assert!(matches!(timeout(Duration::from_secs(4), terminal.next_frame()).await??, TerminalStreamFrame::Bytes(_)));
    // And the connection goes on: a request of the usual kind, an event.
    assert!(ctrl.server_version().await.is_ok());
    ctrl.terminal_write(&sid, &bid, "printf '\\033]0;flown\\007'\n").await?;
    event(&mut events, |e| matches!(e, ControlEvent::BlockEvent { name, .. } if name == "title_changed")).await?;
    Ok(())
}

/// A measurement: how often the first events after a flight leave a gap
/// behind the sessions' answer (an event numbered two past it: the
/// app then asks for everything again). The keys' request makes an
/// event of its own, and goes with the request that begins the events.
#[tokio::test]
#[ignore]
async fn how_often_a_flight_leaves_a_gap_in_the_events() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (plain, _events) = server.connect().await?;
    server.session(&plain, "gaps").await?;
    let actions: Vec<KeymapAction> = (0..40).map(|i| KeymapAction { name: format!("app.test_{i}"), kind: Some("client".into()), ..Default::default() }).collect();
    let (mut gaps, mut seen_any) = (0, 0);
    for turn in 0..200 {
        let asked = vec![
            ("server.status", None),
            ("server.version", None),
            ("hosts.list", None),
            ("client.keymap", Some(ControlClient::keymap_request(&actions, &[], &[])?)),
            ("session.bootstrap", Some(ControlClient::bootstrap_request("all", None, None, &[])?)),
        ];
        let stream = tokio::net::UnixStream::connect(&server.sock).await?;
        let (ctrl, mut events, answers) = ControlClient::connect_asking(stream, "localhost", ClientIdentity::a_test(), None, asked).await?;
        let mut boot = 0;
        for (i, answer) in answers.into_iter().enumerate() {
            let answer = answer.await?;
            if i == 4 {
                boot = answer.seq;
            }
        }
        let mut seqs = Vec::new();
        while let Ok(Some(e)) = timeout(Duration::from_millis(60), events.recv()).await {
            seqs.push(e.seq);
        }
        let (mut last, mut gap) = (0u64, false);
        for seq in seqs.iter().copied().filter(|seq| *seq != 0) {
            gap |= seq > last && seq.saturating_sub(last.max(boot)) > 1;
            last = last.max(seq);
        }
        seen_any += usize::from(!seqs.is_empty());
        if gap {
            gaps += 1;
            eprintln!("turn {turn}: the sessions answered at {boot}, then events {seqs:?}");
        }
        drop(ctrl);
    }
    eprintln!("{gaps} of 200 flights left a gap in their first events ({seen_any} had events at all)");
    Ok(())
}

/// A measurement: how large a terminal's first screen is (the snapshot
/// a new stream begins with) when nothing has scrolled by, and after a
/// flood of 300,000 lines: what catching a terminal up by a new stream
/// costs on the wire.
#[tokio::test]
#[ignore]
async fn how_large_a_terminals_snapshot_is_after_a_flood() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, _events) = server.connect().await?;
    let (sid, _, bid) = server.session(&ctrl, "snapshot").await?;
    ctrl.session_bootstrap("all", Some(&sid), None, &[]).await?;
    let attached = |ctrl: ControlClient, sid: String, bid: String, sock: std::path::PathBuf| async move {
        let ticket = ctrl.data_connect(&sid, &bid, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket;
        let mut terminal = TerminalDataStream::connect_hello(tokio::net::UnixStream::connect(&sock).await?, "localhost", &ticket).await?;
        let (mut bytes, at) = (0usize, std::time::Instant::now());
        let mut all = Vec::new();
        while let Ok(Ok(TerminalStreamFrame::Bytes(chunk))) = timeout(Duration::from_millis(400), terminal.next_frame()).await {
            bytes += chunk.len();
            all.extend_from_slice(&chunk);
        }
        // (`OLO_REX_TEST_SNAPSHOT`: a file to keep it in, to see how it packs.)
        if let Some(file) = std::env::var_os("OLO_REX_TEST_SNAPSHOT") {
            fs::write(file, &all)?;
        }
        Ok::<_, Box<dyn std::error::Error>>((bytes, at.elapsed()))
    };
    sleep(Duration::from_millis(800)).await;
    let (fresh, _) = attached(ctrl.clone(), sid.clone(), bid.clone(), server.sock.clone()).await?;
    ctrl.terminal_write(&sid, &bid, "seq 300000\n").await?;
    sleep(Duration::from_millis(3000)).await;
    let (flooded, took) = attached(ctrl.clone(), sid.clone(), bid.clone(), server.sock.clone()).await?;
    eprintln!("a new stream's first screen: {fresh} bytes with nothing scrolled by; {flooded} bytes after 300,000 lines went by (read in {} ms)", took.as_millis());
    Ok(())
}

/// A measurement: what the server does with a terminal's stream that
/// is read slower than the terminal writes (a narrow link): a million
/// lines written in a second, the stream read at about 300 kB a second.
/// Whether everything written is sent all the same, a new first screen
/// is sent in its place, or the stream is closed.
#[tokio::test]
#[ignore]
async fn what_the_server_does_with_a_stream_read_slowly() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, _events) = server.connect().await?;
    let (sid, _, bid) = server.session(&ctrl, "slow").await?;
    ctrl.session_bootstrap("all", Some(&sid), None, &[]).await?;
    let ticket = ctrl.data_connect(&sid, &bid, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket;
    let mut terminal = TerminalDataStream::connect_hello(tokio::net::UnixStream::connect(&server.sock).await?, "localhost", &ticket).await?;
    sleep(Duration::from_millis(500)).await;
    ctrl.terminal_write(&sid, &bid, "seq 1000000\n").await?;
    let began = std::time::Instant::now();
    let (mut bytes, mut frames, mut snapshots, mut largest, mut ended) = (0usize, 0usize, 0usize, 0usize, "went quiet");
    loop {
        match timeout(Duration::from_secs(3), terminal.next_frame()).await {
            Ok(Ok(TerminalStreamFrame::Bytes(chunk))) => {
                bytes += chunk.len();
                frames += 1;
                largest = largest.max(chunk.len());
                snapshots += chunk.windows(8).filter(|w| w == b"GHOSTSNP").count();
                // (About 300 kB a second.)
                sleep(Duration::from_micros(chunk.len() as u64 * 1_000_000 / 300_000)).await;
            }
            Ok(Ok(TerminalStreamFrame::Closed { code, .. })) => {
                eprintln!("closed with {code}");
                ended = "was closed";
                break;
            }
            Ok(Err(e)) => {
                eprintln!("failed: {e}");
                ended = "failed";
                break;
            }
            Err(_) => break,
        }
    }
    eprintln!(
        "a million lines (6,888,896 bytes) written in a second, read at 300 kB a second: {bytes} bytes came in {frames} frames (the largest {largest}) over {:.1} s, {snapshots} first screens among them, and the stream {ended}",
        began.elapsed().as_secs_f64() - 3.0
    );
    Ok(())
}

#[tokio::test]
#[ignore]
async fn what_the_server_says_as_a_command_runs_is_timed() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, mut events) = server.connect().await?;
    let (sid, _, bid) = server.session(&ctrl, "says").await?;
    ctrl.session_bootstrap("all", Some(&sid), None, &[]).await?;
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    for command in ["sleep 1\n", "true\n", "read -s x\n", "\n", "read -es y\n", "\n"] {
        let t = std::time::Instant::now();
        eprintln!("--- {command:?}");
        ctrl.terminal_write(&sid, &bid, command).await?;
        let until = t + std::time::Duration::from_millis(2600);
        while let Ok(Some(e)) = tokio::time::timeout_at(until.into(), events.recv()).await {
            if let ControlEvent::BlockEvent { name, payload, .. } = e.event
                && (name == "process_changed" || name == "input_mode_changed")
            {
                let short: String = payload.to_string().chars().take(230).collect();
                eprintln!("{:5} ms  {name}  {short}", t.elapsed().as_millis());
            }
        }
        let mode = ctrl.terminal_input_mode(&sid, &bid).await?.payload;
        let process = ctrl.terminal_process(&sid, &bid).await?.payload;
        eprintln!("      asked: echo {} canonical {}; child {:?} foreground {:?}", mode.echo, mode.canonical, process.child.map(|p| (p.pid, p.name)), process.foreground.map(|p| (p.pid, p.name)));
    }
    Ok(())
}

/// OLO_REX_TEST_BIN selects the private server. Pin OLO_REX_TEST_REVISION
/// to exercise an older wire contract on the same build.
#[tokio::test]
#[ignore = "live: isolated Rex executable and its negotiated API"]
async fn negotiated_contract_on_private_server() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, _events) = server.connect().await?;
    negotiated_contract(&server, ctrl, None).await
}

const PINNED_BUILDS: [(&str, u32); 4] = [("1.0.1", 31), ("1.1.0-preview.4", 69), ("1.1.0-snapshot.3927", 75), ("1.1.0-snapshot.3930", 75)];

// A missing host must never create a block on the session server. Use a
// real session and a valid local command so a missing session, bad command
// or malformed layout cannot be mistaken for a routing decision.
#[tokio::test]
#[ignore = "needs the verified preview and snapshot archives in OLO_REX_TEST_BUILDS"]
async fn pinned_missing_host_never_starts_a_local_block() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        if maximum < 45 {
            continue;
        }
        let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?;
        let (old, _old) = server.connect_with_range(ApiRange::pinned(44)).await?;
        let (current, _current) = server.connect_with_range(ApiRange::pinned(45)).await?;
        let (session, _, original) = server.session(&current, "Local session").await?;
        current.session_attach(&session).await?;
        old.session_attach(&session).await?;
        let host = format!("host:{}", Uuid::new_v4());
        let shell = || Some(json!({"command":["/bin/bash"], "cwd":server.dir.join("home")}));
        let flavor = "com.superlogical.terminal.shell";
        let pid = current.terminal_process(&session, &original).await?.payload.child.ok_or("Missing original shell")?.pid;
        for (ctrl, revision) in [(&old, 44), (&current, 45)] {
            assert_eq!((ctrl.api_revision(), ctrl.welcome.api_server_revision), (revision, maximum));
            assert_eq!(ctrl.server_version().await?.payload.version, version);
            assert!(ctrl.hosts_list().await?.payload.hosts.is_empty());
            let flat = ctrl.session_create_block(&session, CreateBlock { flavor, host: Some(&host), options: shell(), ..Default::default() }).await;
            let layout = json!({"session_id":session, "layout":{"block":{"flavor":flavor,"host":host,"options":shell()}}});
            let nested = ctrl.call_raw("session.new_window", Some(layout)).await;
            for reply in [flat, nested] {
                match (revision, reply) {
                    (44, Err(RexError::UnsupportedRevision { required: 45, selected: 44, .. })) => {}
                    (45, Err(RexError::Api(ref e))) if (400..500).contains(&e.status) && e.message.to_ascii_lowercase().contains("host") => {}
                    (_, Err(RexError::Api(e))) => return Err(format!("Unexpected API status {} at revision {revision}", e.status).into()),
                    _ => return Err(format!("Missing host was not refused at revision {revision}").into()),
                }
            }
            let sessions = ctrl.session_list().await?.payload;
            assert!(sessions.len() == 1 && sessions[0].session_id == session);
            let blocks = ctrl.session_list_blocks(&session).await?.payload.blocks;
            assert!(blocks.len() == 1 && blocks[0].block_id.as_deref() == Some(original.as_str()));
            assert_eq!(ctrl.session_view(&session).await?.payload.windows.len(), 1);
            assert!(ctrl.terminal_process(&session, &original).await?.payload.child.is_some_and(|child| child.pid == pid));
        }
        let local = current.session_create_block(&session, CreateBlock { flavor, options: shell(), ..Default::default() }).await?.payload;
        let added = local["block_id"].as_str().ok_or("Missing explicit local block")?;
        assert!(added != original);
        current.block_close(&session, added).await?;
        let layout = json!({"session_id":session,"layout":{"block":{"flavor":flavor,"options":shell()}}});
        current.call_raw("session.new_window", Some(layout)).await?;
        assert_eq!(old.session_view(&session).await?.payload.windows.len(), 2);
        current.session_destroy(&session).await?;
        eprintln!("PASS {version} missing host refused at 44 and 45, explicit local requests accepted");
    }
    Ok(())
}

/// Each case gets its own network namespace and disposable server. Never
/// fall back to an installed executable when a pinned build is missing.
#[tokio::test]
#[ignore = "needs the four verified OLO_REX_TEST_BUILDS archives unpacked by version"]
async fn negotiated_server_matrix() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, max) in PINNED_BUILDS {
        let exe = root.join(version).join("rex");
        for revision in [19, 20, 21, 22, 26, 30, 31, 33, 35, 41, 45, 47, 64, 69, 75].into_iter().filter(|r| *r <= max) {
            let mut server = Scratch::start_with(Some(exe.clone())).await?.ok_or("Could not launch the selected server")?;
            let (ctrl, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
            assert_eq!(ctrl.api_revision(), revision);
            assert_eq!(ctrl.welcome.api_server_revision, max);
            negotiated_contract(&server, ctrl, Some(version)).await?;
            timeout(Duration::from_secs(15), recover_connections(&mut server, revision, max)).await??;
            eprintln!("PASS {version}@{revision}");
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs the two verified API 75 snapshots in OLO_REX_TEST_BUILDS"]
async fn local_snapshot_diagnostics_report_the_running_instance() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        if maximum != 75 {
            continue;
        }
        let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?;
        let (older, _events) = server.connect_with_range(ApiRange::pinned(69)).await?;
        assert_eq!(older.welcome.api_server_revision, maximum);
        assert!(!older.capabilities().can_request_local_diagnostics());
        assert!(matches!(older.call_raw("server.diagnostics", None).await, Err(RexError::UnsupportedRevision { required: 75, selected: 69, .. })));

        let (ctrl, _events) = server.connect_with_range(ApiRange::pinned(75)).await?;
        assert_eq!(ctrl.server_version().await?.payload.version, version);
        assert!(ctrl.capabilities().can_request_local_diagnostics());
        let status = ctrl.server_status().await?.payload;
        let report = ctrl.call_raw("server.diagnostics", Some(json!({}))).await?.payload;
        assert_ne!(status.pid, 0);
        assert!(!status.instance_id.is_empty());
        assert_eq!(report["pid"].as_u64(), Some(u64::from(status.pid)));
        assert!(report["instance_id"].as_str() == Some(status.instance_id.as_str()));
        assert_eq!(report["counts"]["sessions"].as_u64(), Some(status.session_count as u64));
        for field in ["sessions", "windows", "blocks", "clients", "attachments", "data_streams"] {
            assert!(report["counts"][field].is_u64(), "Missing count for {field}");
        }
        assert!(report["process"]["memory_bytes"].as_u64().is_some_and(|n| n > 0));
        for section in ["terminals", "sessions", "clients", "goroutines", "runtime_metrics", "malloc"] {
            assert!(report[section].is_null(), "Unexpected section {section}");
        }
        eprintln!("PASS {version} local diagnostics at 75, rejected at 69");
    }
    Ok(())
}

// Only a private, empty shell supplies resume metadata. Inspect tunnel and
// pairing capabilities without opening a listener or a pairing window.
#[tokio::test]
#[ignore = "needs the verified 1.0.1 and preview.4 builds in OLO_REX_TEST_BUILDS"]
async fn pinned_creator_options_follow_each_selected_revision() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum, revisions) in [("1.0.1", 31, 23..=31), ("1.1.0-preview.4", 69, 37..=38)] {
        let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?;
        for revision in revisions {
            let (ctrl, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
            assert_eq!(ctrl.api_revision(), revision);
            assert_eq!(ctrl.welcome.api_server_revision, maximum);
            assert_eq!(ctrl.server_version().await?.payload.version, version);
            let list = ctrl.block_creator_list().await?.payload;
            let terminal = list.creators.iter().find(|c| c.name == "com.superlogical.terminal").ok_or("terminal missing")?;
            let tunnel = list.creators.iter().find(|c| c.name == "com.superlogical.tunnel").ok_or("tunnel missing")?;
            for name in ["com.superlogical.tunnel.dial", "com.superlogical.tunnel.listen"] {
                let flavor = tunnel.flavors.iter().find(|f| f.flavor == name).ok_or("missing tunnel flavor")?;
                let props = &flavor.options_schema.as_ref().ok_or("missing tunnel schema")?["properties"];
                assert!(props.get("port").is_some());
                assert_eq!(props.get("path").is_some(), revision >= 28);
                assert_eq!(props.get("ssh_agent").is_some(), name.ends_with(".listen") && revision >= 29);
            }
            let info = &tunnel.api.methods["info"]["output_schema"]["properties"];
            assert_eq!(info.get("requested_path").is_some(), revision >= 28);
            assert_eq!(info.get("ssh_agent").is_some(), revision >= 29);
            assert_eq!(ctrl.supports("server.pairing.open"), revision >= 30);
            assert_eq!(terminal.api.events.contains_key("program_resume_changed"), revision >= 24);
            assert_eq!(terminal.api.methods.contains_key("program_resume_records"), revision >= 24);
            if let Some(method) = terminal.api.methods.get("program_resume_records") {
                let fields = &method["output_schema"]["properties"]["records"]["items"]["properties"];
                assert!(fields.get("owner").is_some());
                for (field, since) in [("reported_command", 25), ("source", 27), ("env", 31), ("program_path", 38)] {
                    assert_eq!(fields.get(field).is_some(), revision >= since, "{field} at {revision}");
                }
            }
            if revision <= 24 {
                let (session, _, block) = server.session(&ctrl, "Resume metadata").await?;
                ctrl.session_attach(&session).await?;
                let result = ctrl.terminal_program_resume_records(&session, &block).await;
                if revision == 23 {
                    assert!(matches!(result, Err(RexError::UnsupportedRevision { selected: 23, required: 24, .. })));
                } else {
                    assert!(result?.payload.is_empty());
                }
                ctrl.session_destroy(&session).await?;
            }
            ctrl.close();
            eprintln!("PASS {version} creator catalog at {revision}, maximum {maximum}");
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs the four verified OLO_REX_TEST_BUILDS archives unpacked by version"]
async fn pinned_client_membership_and_window_transfer() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?;
        timeout(Duration::from_secs(20), client_membership_and_transfer(&server, version, maximum)).await??;
        eprintln!("PASS {version} client inspection, detach and transfer at 21 and 22");
    }
    Ok(())
}

// Check a peer by its ID even when both clients have the same label.
// Keep principals, action arguments and session IDs out of the test output.
async fn inspect_peer(caller: &ControlClient, target: &str, sessions: &[String], action: &str) -> Result {
    #[derive(serde::Deserialize)]
    struct Inspection {
        client: ConnectedClient,
        actions: Option<Vec<KeymapAction>>,
    }
    let clients = caller.client_list().await?.payload;
    assert_eq!(clients.len(), 2);
    let listed = clients.iter().find(|c| c.client_id == target).ok_or("Missing peer in client.list")?;
    let report = caller.call::<Inspection>("client.inspect", Some(json!({"client_id":target}))).await?.payload;
    assert!(report.client.client_id == target && report.client.principal == listed.principal);
    assert!(report.client.connected_at == listed.connected_at && !listed.connected_at.is_empty());
    for client in [listed, &report.client] {
        assert!(client.info.as_ref().is_some_and(|info| info.label.as_deref() == Some("Fixture") && info.kind.as_deref() == Some("app")));
        assert!(client.session_ids.as_deref().unwrap_or_default() == sessions);
    }
    let actions = report.actions.unwrap_or_default();
    assert!(actions.len() == 1 && actions[0].name == action);
    Ok(())
}

async fn client_membership_and_transfer(server: &Scratch, version: &str, maximum: u32) -> Result {
    let (writer, mut events) = server.connect_with_range(ApiRange::pinned(22)).await?;
    let (reader, _events) = server.connect_with_range(ApiRange::pinned(21)).await?;
    writer.session_bootstrap("all", None, Some(&[]), &[]).await?;
    let writer_id = writer.client_id().ok_or("Missing writer ID")?;
    let reader_id = reader.client_id().ok_or("Missing reader ID")?;
    assert!(writer_id != reader_id);
    let declare = |name: &str| [KeymapAction { name: name.to_owned(), kind: Some("client".into()), ..Default::default() }];
    for (client, selected, action) in [(&writer, 22, "fixture.writer"), (&reader, 21, "fixture.reader")] {
        assert_eq!((client.api_revision(), client.welcome.api_server_revision), (selected, maximum));
        assert_eq!(client.server_version().await?.payload.version, version);
        client.client_set_label("Fixture").await?;
        client.client_keymap(&declare(action), &[], &[]).await?;
    }
    let (from, tab, pane) = server.session(&writer, "Source").await?;
    let (to, other, sibling) = server.session(&writer, "Destination").await?;
    writer.session_attach(&from).await?;
    writer.session_attach(&to).await?;
    reader.session_attach(&from).await?;
    let mut both = [from.clone(), to.clone()];
    both.sort_unstable();
    inspect_peer(&reader, writer_id, &both, "fixture.writer").await?;
    inspect_peer(&writer, reader_id, std::slice::from_ref(&from), "fixture.reader").await?;

    let pid = writer.terminal_process(&from, &pane).await?.payload.child.ok_or("Missing source shell")?.pid;
    reader.session_detach(&from).await?;
    reader.client_keymap(&declare("fixture.changed"), &[], &[]).await?;
    inspect_peer(&writer, reader_id, &[], "fixture.changed").await?;
    let scoped = reader.call_raw("client.list", Some(json!({"session_id":from}))).await?.payload;
    assert!(scoped["clients"].as_array().is_some_and(|items| items.len() == 1 && items[0]["client_id"].as_str() == Some(writer_id)));
    reader.session_attach(&from).await?;
    reader.session_attach(&to).await?;
    inspect_peer(&writer, reader_id, &both, "fixture.changed").await?;

    // Leave a second tab behind so both session revisions remain observable.
    writer.session_new_window_with_focus(&from, None, Some(json!({"command":["/bin/bash"], "cwd":server.dir.join("home")})), false).await?;
    let denied = reader.session_transfer_window(&from, &tab, &to, Some(&other), Some(true)).await;
    assert!(matches!(denied, Err(RexError::UnsupportedRevision { selected: 21, required: 22, .. })));
    let left = writer.session_view(&from).await?.payload;
    let right = writer.session_view(&to).await?.payload;
    assert!(left.find_block(&pane).is_some() && right.find_block(&pane).is_none());
    let transfer = writer.session_transfer_window(&from, &tab, &to, Some(&other), Some(true)).await?.payload;
    assert!(transfer.revision > left.revision && transfer.to_revision > right.revision);
    for client in [&writer, &reader] {
        let left = client.session_view(&from).await?.payload;
        let right = client.session_view(&to).await?.payload;
        assert!(left.revision >= transfer.revision && right.revision >= transfer.to_revision);
        assert!(left.find_block(&pane).is_none());
        assert!(right.find_block(&pane).is_some_and(|(window, _, _)| window.window_id == tab));
        assert!(right.find_block(&sibling).is_some_and(|(window, _, _)| window.window_id == other));
        assert!(right.windows.first().is_some_and(|w| w.window_id == tab));
        assert!(client.terminal_process(&to, &pane).await?.payload.child.is_some_and(|child| child.pid == pid));
    }
    reader.close();
    event(&mut events, |e| matches!(e, ControlEvent::ClientLeft { client_id } if client_id == reader_id)).await?;
    assert!(matches!(writer.call_raw("client.inspect", Some(json!({"client_id":reader_id}))).await, Err(RexError::Api(_))));
    let remaining = writer.client_list().await?.payload;
    assert!(remaining.len() == 1 && remaining[0].client_id == writer_id);
    writer.session_destroy(&from).await?;
    writer.session_destroy(&to).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs the verified preview and snapshot archives in OLO_REX_TEST_BUILDS"]
async fn pinned_block_events_and_capture_area() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        if maximum < 37 {
            continue;
        }
        let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?;
        timeout(Duration::from_secs(20), block_events_and_capture(&server, version, maximum)).await??;
        eprintln!("PASS {version} block events and area capture at 35, 36 and 37");
    }
    Ok(())
}

async fn block_events_and_capture(server: &Scratch, version: &str, maximum: u32) -> Result {
    let (writer, mut early) = server.connect_with_range(ApiRange::pinned(35)).await?;
    let (observer, mut richer) = server.connect_with_range(ApiRange::pinned(36)).await?;
    let (viewer, _events) = server.connect_with_range(ApiRange::pinned(37)).await?;
    let (session, _, base) = server.session(&writer, "Capture").await?;
    for (client, selected) in [(&writer, 35), (&observer, 36), (&viewer, 37)] {
        assert_eq!((client.api_revision(), client.welcome.api_server_revision), (selected, maximum));
        assert_eq!(client.server_version().await?.payload.version, version);
        client.session_attach(&session).await?;
    }
    let split = writer.session_new_split(&session, Some(&base), "right", Some(json!({"command":["/bin/bash"]}))).await?;
    let pane = split.payload["block_ids"][0].as_str().ok_or("Missing new pane")?;
    for (events, rich) in [(&mut early, false), (&mut richer, true)] {
        let created = event(events, |e| matches!(e, ControlEvent::BlockCreated { session_id, block_id, .. } if session_id == &session && block_id == pane)).await?;
        let ControlEvent::BlockCreated { info, .. } = created else { unreachable!() };
        if rich {
            assert_eq!(info.creator_name, "com.superlogical.terminal");
            assert_eq!(info.flavor, "com.superlogical.terminal.shell");
        }
    }
    writer.session_set_block_label(&session, pane, "Columns").await?;
    writer.terminal_resize(&session, pane, 80, 24, Some(8), Some(16)).await?;
    // The echoed command never contains either completed row. The marker
    // appears only after the shell has actually drawn the two rows.
    let command = r"printf '\033[2J\033[Haaa%sbbb\033[2;1Hccc%sddd\033[5;1H' ONE TWO";
    let input = [InputPart::Text(command.into()), InputPart::Key("enter".into())];
    assert!(writer.terminal_input(&session, pane, &input).await?.payload.bytes_written > 0);
    timeout(Duration::from_secs(5), async {
        loop {
            let whole = observer.terminal_format(&session, pane, "text").await?.payload;
            if whole.contains("aaaONEbbb") && whole.contains("cccTWOddd") {
                return Ok::<_, RexError>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let point = |x, y| Some(CapturePoint::Cell { tag: CaptureOrigin::Active, x, y });
    let mut area = CaptureArea { from: point(3, 0), to: point(5, 1), rectangle: Some(true) };
    let refused = observer.terminal_format_area(&session, pane, "text", Some(&area)).await;
    assert!(matches!(refused, Err(RexError::UnsupportedRevision { selected: 36, required: 37, .. })));
    for _ in 0..2 {
        let selected = viewer.terminal_format_area(&session, pane, "text", Some(&area)).await?.payload;
        assert!(selected.lines().eq(["ONE", "TWO"]), "Rectangle included adjacent cells or omitted part of the selection");
        std::mem::swap(&mut area.from, &mut area.to);
    }

    writer.block_close(&session, pane).await?;
    for (events, rich) in [(&mut early, false), (&mut richer, true)] {
        let closed = event(events, |e| matches!(e, ControlEvent::BlockClosed { session_id, block_id, .. } if session_id == &session && block_id == pane)).await?;
        let ControlEvent::BlockClosed { creator_name, flavor, label, reason, .. } = closed else { unreachable!() };
        if rich {
            assert_eq!(creator_name.as_deref(), Some("com.superlogical.terminal"));
            assert_eq!(flavor.as_deref(), Some("com.superlogical.terminal.shell"));
            assert_eq!(label.as_deref(), Some("Columns"));
            assert!(reason.as_deref().is_some_and(|s| !s.is_empty()));
        }
    }
    let view = viewer.session_view(&session).await?.payload;
    assert!(view.find_block(pane).is_none() && view.find_block(&base).is_some());
    writer.session_destroy(&session).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs the four verified OLO_REX_TEST_BUILDS archives unpacked by version"]
async fn pinned_focus_history_reverses_each_change_once() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?;
        let (ctrl, _events) = server.connect_with_range(ApiRange::pinned(maximum)).await?;
        assert_eq!(ctrl.server_version().await?.payload.version, version);
        assert_eq!(ctrl.supports("server.focus_history.reverse"), maximum >= 69);
        let (sid, tab, first) = server.session(&ctrl, "History").await?;
        ctrl.session_attach(&sid).await?;
        let shell = || Some(json!({"command":["/bin/bash"],"cwd":server.dir.join("home")}));
        let second = ctrl.session_new_split(&sid, Some(&first), "down", shell()).await?.payload;
        let second = second["block_ids"][0].as_str().ok_or("Missing second pane")?;
        let third = ctrl.session_new_split(&sid, Some(second), "right", shell()).await?.payload;
        let third = third["block_ids"][0].as_str().ok_or("Missing third pane")?;
        for id in [first.as_str(), second, third] {
            ctrl.session_focus_block(&sid, id).await?;
        }
        let mut cursor = None;
        for target in [second, first.as_str()] {
            let moved = ctrl.focus_history_reverse(&sid, cursor).await?.payload;
            assert_eq!(moved["reversed"], true);
            assert!(moved["session_id"].as_str() == Some(sid.as_str()) && moved["window_id"].as_str() == Some(tab.as_str()));
            assert!(moved["block_id"].as_str() == Some(target));
            cursor = Some(moved["cursor"].as_u64().ok_or("Missing next history cursor")?);
            let view = ctrl.session_view(&sid).await?.payload;
            assert!(view.active_window().is_some_and(|w| w.focused_block_id.as_deref() == Some(target)));
        }
        ctrl.session_destroy(&sid).await?;
        eprintln!("PASS {version} reverse focus with cursor at {maximum}");
    }
    Ok(())
}

/// Keep the private client-to-server stream open while withholding
/// replies. A second client must see the new process before disconnect.
#[tokio::test]
#[ignore = "needs the four verified OLO_REX_TEST_BUILDS archives unpacked by version"]
async fn a_lost_session_or_floating_pane_reply_keeps_the_original_program() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        for floating in [false, true] {
            let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not start the private server")?;
            let method = if floating { "session.new_layer" } else { "session.create" };
            eprintln!("Interrupt {method} on Rex {version} at {maximum}");
            timeout(Duration::from_secs(20), lost_creation(&server, maximum, floating)).await??;
            eprintln!("PASS {method} on Rex {version} at {maximum}");
        }
    }
    Ok(())
}

async fn lost_creation(server: &Scratch, revision: u32, floating: bool) -> Result {
    use tokio::{io::copy, net::UnixStream, sync::oneshot};

    let (client, relay) = tokio::io::duplex(64 * 1024);
    let socket = UnixStream::connect(&server.sock).await?;
    let (stop, hold) = oneshot::channel();
    let (ready, held) = oneshot::channel();
    let mut pipe = tokio::task::JoinSet::new();
    pipe.spawn(async move {
        let (mut from_app, mut to_app) = tokio::io::split(relay);
        let (mut from_server, mut to_server) = socket.into_split();
        let replies = async {
            tokio::select! {
                _ = copy(&mut from_server, &mut to_app) => return,
                _ = hold => {}
            }
            let _ = ready.send(());
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = copy(&mut from_app, &mut to_server) => {}
            _ = replies => {}
        }
    });

    let (owner, _events) = ControlClient::connect_with_range(client, "localhost", ClientIdentity::olo_rex(None), None, ApiRange::pinned(revision)).await?;
    // The desktop bootstraps before creating a session. Without any
    // subscription or attachment, the server has no client to resume.
    let boot = owner.session_bootstrap("all", None, None, &[]).await?.payload;
    assert_eq!(owner.client_id(), Some(boot.client_id.as_str()));
    assert!(boot.attach_all.sessions.is_empty());
    let instance = owner.server_status().await?.payload.instance_id;
    owner.server_whoami().await?;
    let (observer, _events2) = server.connect_with_range(ApiRange::pinned(revision)).await?;
    assert!(observer.session_list().await?.payload.is_empty());
    let layout = json!({"block":{"flavor":"com.superlogical.terminal.shell","options":{"shell":"none","command":["/bin/bash"],"cwd":server.dir.join("home")}}});
    let intent = if floating {
        let (sid, tab, _) = server.session(&owner, "Terminal").await?;
        owner.session_attach(&sid).await?;
        owner.creation_intent("session.new_layer", json!({"session_id":sid,"window_id":tab,"bounds":[0.1,0.1,0.7,0.7],"focus":true,"layout":layout}))?
    } else {
        owner.creation_intent("session.create", json!({"label":"Terminal","initial_windows":[{"layout":layout}]}))?
    };
    stop.send(()).unwrap();
    held.await?;
    let creation = owner.create(&intent);
    tokio::pin!(creation);
    let before = tokio::select! {
        _ = &mut creation => return Err("The request finished before the test closed its connection".into()),
        shells = created_programs(&observer, floating) => shells?,
    };
    pipe.abort_all();
    assert!(creation.await.is_err());
    owner.disconnected().await;
    while observer.client_list().await?.payload.iter().any(|c| c.client_id == boot.client_id && c.connection_state.as_deref() == Some("connected")) {
        sleep(Duration::from_millis(25)).await;
    }
    let socket = UnixStream::connect(&server.sock).await?;
    let (back, _events3) = ControlClient::connect_with_range(socket, "localhost", ClientIdentity::olo_rex(None), owner.reconnect_token(), ApiRange::pinned(revision)).await?;
    assert!(back.welcome.client.as_ref().is_some_and(|id| id.resumed));
    assert!(owner.client_id().is_some() && back.client_id() == owner.client_id() && !back.same_connection(&owner));
    assert_eq!(back.server_status().await?.payload.instance_id, instance);
    back.server_whoami().await?;
    if floating {
        back.session_attach(&before.0).await?;
    }
    let reply = back.create(&intent).await?.payload;
    let (sid, tab, pane, layer, _) = &before;
    if floating {
        assert_eq!(reply["layer_id"].as_str(), Some(layer.as_str()));
        assert_eq!(reply["block_ids"], json!([pane]));
    } else {
        assert_eq!(reply["session_id"].as_str(), Some(sid.as_str()));
        assert_eq!(reply["initial_windows"][0]["window_id"].as_str(), Some(tab.as_str()));
        assert_eq!(reply["initial_windows"][0]["block_ids"], json!([pane]));
    }
    assert_eq!(created_programs(&observer, floating).await?, before);
    Ok(())
}

// Capture both the new shell and the original tile under a new float.
async fn created_programs(ctrl: &ControlClient, floating: bool) -> Result<(String, String, String, String, Vec<(String, u32)>)> {
    let expected = 1 + usize::from(floating);
    let mut attached = false;
    loop {
        let sessions = ctrl.session_list().await?.payload;
        assert!(sessions.len() <= 1);
        if let Some(s) = sessions.first() {
            let view = if attached {
                ctrl.session_view(&s.session_id).await?.payload
            } else {
                attached = true;
                ctrl.session_attach(&s.session_id).await?.payload.view
            };
            assert!(view.windows.len() <= 1);
            if let Some(tab) = view.active_window().filter(|w| w.layers.len() >= expected) {
                assert_eq!(tab.layers.len(), expected);
                let mut jobs = Vec::new();
                for block in tab.all_blocks() {
                    let status = ctrl.terminal_process(&s.session_id, &block.block_id).await?.payload;
                    if let Some(child) = status.child {
                        jobs.push((block.block_id.clone(), child.pid));
                    }
                }
                if jobs.len() == expected {
                    assert_eq!(tab.all_blocks().count(), expected);
                    let pane = tab.focused_block_id.as_ref().ok_or("No selected shell")?;
                    let (_, layer, _) = view.find_block(pane).ok_or("Missing selected layer")?;
                    assert_eq!(layer.layer_kind(), if floating { LayerKind::Floating } else { LayerKind::Tiled });
                    jobs.sort();
                    return Ok((s.session_id.clone(), tab.window_id.clone(), pane.clone(), layer.layer_id.clone(), jobs));
                }
            }
        }
        sleep(Duration::from_millis(25)).await;
    }
}

/// All six connections see the same private session. Hold the installed
/// build fixed while crossing the Undo, tiled zoom and creation boundaries.
#[tokio::test]
#[ignore = "needs the four verified OLO_REX_TEST_BUILDS archives unpacked by version"]
async fn pinned_workspace_boundaries() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        let mut server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("Could not launch the selected server")?;
        eprintln!("Workspace boundaries on Rex {version}, maximum {maximum}");
        timeout(Duration::from_secs(30), workspace_boundaries(&mut server, version, maximum)).await??;
        eprintln!("PASS {version} at 19, 20, 21, 25, 26 and {maximum}");
    }
    Ok(())
}

async fn workspace_boundaries(server: &mut Scratch, version: &str, maximum: u32) -> Result {
    let check_build = async |ctrl: &ControlClient, revision: u32| -> Result {
        assert_eq!(ctrl.api_revision(), revision);
        assert_eq!(ctrl.welcome.api_server_revision, maximum);
        let installed = ctrl.server_version().await?.payload;
        assert_eq!(installed.version, version);
        assert_eq!(installed.api_revision, maximum);
        assert_eq!(ctrl.supports("client.undo_close"), revision >= 20);
        Ok(())
    };
    // An orderly client.close would retire the client. Drop just the test
    // transport so the same client can resume after losing the reply.
    let socket = tokio::net::UnixStream::connect(&server.sock).await?.into_std()?;
    let interrupt = socket.try_clone()?;
    let socket = tokio::net::UnixStream::from_std(socket)?;
    let (owner, _events) = ControlClient::connect_unix_with_range(socket, ClientIdentity::olo_rex(None), ApiRange::pinned(26)).await?;
    check_build(&owner, 26).await?;
    let instance = owner.server_status().await?.payload;
    owner.server_whoami().await?;
    let (sid, tab, base) = server.session(&owner, "Nested layout").await?;
    owner.session_attach(&sid).await?;
    let options = json!({"shell":"none","command":["/bin/bash"],"cwd":server.dir.join("home")});
    let leaf = json!({"block":{"flavor":"com.superlogical.terminal.shell","options":options}});
    let payload = json!({"session_id":sid,"anchor_id":base,"direction":"horizontal","side":"after","ratio":0.7,"focus":true,
        "layout":{"split":{"direction":"vertical","ratio":0.5,"before":leaf,"after":leaf}}});
    let intent = owner.creation_intent("session.new_split", payload.clone())?;
    let made = owner.create(&intent).await?.payload;
    let top = made["block_ids"][0].as_str().ok_or("Missing upper pane")?;
    let bottom = made["block_ids"][1].as_str().ok_or("Missing lower pane")?;
    assert!(top != bottom && top != base && bottom != base);
    assert!(made["split_ids"][0].is_string());
    let same_split = |reply: &Value| {
        assert_eq!(reply["anchor_id"], base);
        assert_eq!(reply["block_ids"], made["block_ids"]);
        assert_eq!(reply["split_ids"], made["split_ids"]);
    };
    let nested = |view: &SessionView| {
        assert_eq!(view.windows.len(), 1);
        let (window, layer, _) = view.find_block(&base).unwrap();
        assert_eq!(window.window_id, tab);
        assert_eq!(layer.layer_kind(), LayerKind::Tiled);
        assert_eq!(layer.blocks.len(), 3);
        let root = layer.layout.as_ref().unwrap().split.as_ref().unwrap();
        assert_eq!(root.direction, SplitDirection::Horizontal);
        assert!((root.ratio - 0.7).abs() < 1e-6);
        assert_eq!(root.before.block_id.as_ref(), Some(&base));
        let pair = root.after.split.as_ref().unwrap();
        assert_eq!(pair.direction, SplitDirection::Vertical);
        assert_eq!(pair.before.block_id.as_deref(), Some(top));
        assert_eq!(pair.after.block_id.as_deref(), Some(bottom));
        assert!(view.find_block(top).is_some() && view.find_block(bottom).is_some());
    };
    let first = owner.session_view(&sid).await?.payload;
    nested(&first);
    same_split(&owner.create(&intent).await?.payload);
    let repeated = owner.session_view(&sid).await?.payload;
    nested(&repeated);
    assert_eq!(repeated.revision, first.revision);
    let pid = owner.terminal_process(&sid, bottom).await?.payload.child.ok_or("Missing split shell")?.pid;

    let (old, _old) = server.connect_with_range(ApiRange::pinned(19)).await?;
    let (undo, _undo) = server.connect_with_range(ApiRange::pinned(20)).await?;
    let (zoom, _zoom) = server.connect_with_range(ApiRange::pinned(21)).await?;
    let (unkeyed, _unkeyed) = server.connect_with_range(ApiRange::pinned(25)).await?;
    let (latest, _latest) = server.connect_with_range(ApiRange::pinned(maximum)).await?;
    let peers = [(&old, 19), (&undo, 20), (&zoom, 21), (&unkeyed, 25), (&latest, maximum)];
    for (peer, rev) in peers {
        check_build(peer, rev).await?;
        nested(&peer.session_attach(&sid).await?.payload.view);
    }
    assert!(matches!(unkeyed.creation_intent("session.new_split", payload), Err(RexError::UnsupportedRevision { required: 26, selected: 25, .. })));
    assert!(matches!(old.block_close_with_undo(&sid, bottom, 60).await, Err(RexError::UnsupportedRevision { required: 20, selected: 19, .. })));
    assert!(matches!(old.client_undo_close().await, Err(RexError::UnsupportedRevision { required: 20, selected: 19, .. })));
    nested(&latest.session_view(&sid).await?.payload);

    // A request queues behind the owner. Once it is released the second
    // client keeps that pane, including across the first client's return.
    owner.session_claim_blocks(&sid, &[base.clone(), top.to_owned()], true).await?;
    latest.session_claim_blocks(&sid, std::slice::from_ref(&base), false).await?;
    let held = latest.session_view(&sid).await?.payload;
    assert!(held.find_block(&base).unwrap().2.owner.as_deref() == owner.client_id());
    owner.session_disown_block(&sid, &base).await?;
    let handed = latest.session_view(&sid).await?.payload;
    assert!(handed.find_block(&base).unwrap().2.owner.as_deref() == latest.client_id());
    interrupt.shutdown(std::net::Shutdown::Both)?;
    owner.disconnected().await;
    let socket = tokio::net::UnixStream::connect(&server.sock).await?;
    let (resumed, _resumed) = ControlClient::connect_with_range(socket, "localhost", ClientIdentity::olo_rex(None), owner.reconnect_token(), ApiRange::pinned(26)).await?;
    check_build(&resumed, 26).await?;
    assert!(!owner.same_connection(&resumed));
    assert!(resumed.welcome.client.as_ref().is_some_and(|client| client.resumed));
    assert!(owner.client_id().is_some() && owner.client_id() == resumed.client_id());
    assert_eq!(resumed.server_status().await?.payload.instance_id, instance.instance_id);
    resumed.server_whoami().await?;
    same_split(&resumed.create(&intent).await?.payload);
    let back = resumed.session_view(&sid).await?.payload;
    nested(&back);
    assert!(back.find_block(&base).unwrap().2.owner.as_deref() == latest.client_id());
    assert!(back.find_block(top).unwrap().2.owner.as_deref() == resumed.client_id());
    assert_eq!(resumed.terminal_process(&sid, bottom).await?.payload.child.unwrap().pid, pid);

    undo.block_close_with_undo(&sid, bottom, 60).await?;
    assert!(latest.session_view(&sid).await?.payload.find_block(bottom).is_none());
    let restored = undo.client_undo_close().await?.payload;
    assert_eq!(restored.session_id.as_ref(), Some(&sid));
    assert_eq!(restored.window_id.as_ref(), Some(&tab));
    assert_eq!(restored.block_id.as_deref(), Some(bottom));
    nested(&old.session_view(&sid).await?.payload);
    assert_eq!(latest.terminal_process(&sid, bottom).await?.payload.child.unwrap().pid, pid);

    let float = latest.session_new_layer(&sid, Some(&tab), [0.1, 0.1, 0.5, 0.6], true, Some(options)).await?.payload;
    let pane = float["block_ids"][0].as_str().ok_or("Missing floating pane")?;
    zoom.session_zoom_block(&sid, Some(top), Some(true)).await?;
    latest.session_zoom_block(&sid, Some(pane), Some(true)).await?;
    for (peer, revision) in peers {
        let view = peer.session_view(&sid).await?.payload;
        nested(&view);
        let window = &view.windows[0];
        assert_eq!(window.zoomed_block_id.as_deref(), Some(pane));
        assert_eq!(window.tiled_zoomed_block_id.as_deref(), (revision >= 21).then_some(top));
    }
    latest.session_zoom_block(&sid, Some(pane), Some(false)).await?;
    assert_eq!(zoom.session_view(&sid).await?.payload.windows[0].tiled_zoomed_block_id.as_deref(), Some(top));
    zoom.session_zoom_block(&sid, Some(top), Some(false)).await?;
    nested(&latest.session_view(&sid).await?.payload);

    server.replace().await?;
    resumed.disconnected().await;
    let (new, _new) = server.connect_with_range(ApiRange::pinned(26)).await?;
    let replacement = new.server_status().await?.payload;
    assert_eq!(replacement.host_id, instance.host_id);
    assert_ne!(replacement.instance_id, instance.instance_id);
    new.server_whoami().await?;
    assert!(matches!(new.create(&intent).await, Err(RexError::Protocol(_))));
    assert!(new.session_list().await?.payload.is_empty());
    Ok(())
}

/// A broken client connection leaves the program alive. Replacing the
/// server with restore disabled retires that program and its old handles.
async fn recover_connections(server: &mut Scratch, revision: u32, maximum: u32) -> Result {
    let (first, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
    let original = first.server_status().await?.payload;
    assert!(!original.instance_id.is_empty());
    let (session, tab, block) = server.session(&first, "recover").await?;
    first.session_attach(&session).await?;
    let pid = first.terminal_process(&session, &block).await?.payload.child.ok_or("Missing the original shell")?.pid;
    first.close();
    first.disconnected().await;
    let (second, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
    assert!(!first.same_connection(&second));
    assert_eq!(second.api_revision(), revision);
    let boot = second.session_bootstrap("all", Some(&session), None, &[]).await?.payload;
    assert_eq!(original.instance_id, boot.server_status.instance_id);
    second.session_attach(&session).await?;
    let view = second.session_view(&session).await?.payload;
    assert_eq!(view.find_block(&block).ok_or("The pane disappeared on reconnect")?.0.window_id, tab);
    assert_eq!(second.terminal_process(&session, &block).await?.payload.child.ok_or("The shell exited on reconnect")?.pid, pid);
    second.terminal_resize(&session, &block, 90, 25, Some(8), Some(16)).await?;

    server.replace().await?;
    second.disconnected().await;
    assert!(second.is_closed() && !second.supports("session.view"));
    assert!(second.session_view(&session).await.is_err());
    let (next, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
    assert!(!second.same_connection(&next));
    let boot = next.session_bootstrap("all", None, None, &[]).await?.payload;
    assert_ne!(boot.server_status.instance_id, original.instance_id);
    assert_eq!(boot.server_status.host_id, original.host_id);
    assert_eq!((next.api_revision(), next.welcome.api_server_revision), (revision, maximum));
    assert!(next.session_list().await?.payload.is_empty());
    assert!(next.session_view(&session).await.is_err());
    let (created, _, pane) = server.session(&next, "after replacement").await?;
    assert_ne!(created, session);
    assert_ne!(pane, block);
    next.session_attach(&created).await?;
    next.terminal_resize(&created, &pane, 83, 27, Some(8), Some(16)).await?;
    assert_eq!(next.supports("client.undo_close"), revision >= 20);
    assert_eq!(next.supports("session.transfer_window"), revision >= 22);
    next.session_destroy(&created).await?;
    next.close();
    Ok(())
}

async fn negotiated_contract(server: &Scratch, ctrl: ControlClient, expected: Option<&str>) -> Result {
    let selected = ctrl.api_revision();
    let maximum = ctrl.welcome.api_server_revision;
    assert_eq!(selected, ctrl.capabilities().offered.max.min(maximum));
    let bootstrap = ctrl.session_bootstrap("all", None, None, &[]).await?.payload;
    let version = ctrl.server_version().await?.payload;
    eprintln!("Rex {} {}, maximum {maximum}, selected {selected}", version.version, version.commit);
    if let Some(expected) = expected {
        assert_eq!(version.version, expected);
    }
    assert_eq!(version.api_revision, maximum);
    assert_eq!(ctrl.capabilities().instance_id().as_deref(), Some(bootstrap.server_status.instance_id.as_str()));
    let creators = ctrl.block_creator_list().await?.payload;
    let terminal = creators.creators.iter().find(|c| c.name == "com.superlogical.terminal").ok_or("terminal missing")?;
    let keys = ctrl.client_keymap(&[], &[], &[]).await?.payload;
    let actions = keys.actions.unwrap_or_default();
    for (method, revision) in [("program_resume_records", 24), ("input", 35)] {
        let qualified = format!("com.superlogical.terminal.{method}");
        assert_eq!(terminal.api.methods.contains_key(method), selected >= revision, "creator {method}");
        assert_eq!(ctrl.supports(&qualified), selected >= revision, "capability {method}");
        assert_eq!(actions.iter().any(|a| a.name == qualified), selected >= revision, "action {method}");
    }
    assert_eq!(ctrl.supports("client.undo_close"), selected >= 20);
    assert_eq!(ctrl.supports("session.transfer_window"), selected >= 22);
    let (old, _other_events) = server.connect_with_range(ApiRange::pinned(19)).await?;
    assert_eq!(old.api_revision(), 19);
    assert!(matches!(old.client_undo_close().await, Err(RexError::UnsupportedRevision { selected: 19, .. })));
    assert!(old.session_create_block("missing", CreateBlock { flavor: "com.superlogical.terminal.shell", host: Some("other"), ..Default::default() }).await.is_err());
    let (sid, _, bid) = server.session(&ctrl, "contract").await?;
    ctrl.session_attach(&sid).await?;
    ctrl.terminal_resize(&sid, &bid, 80, 24, Some(8), Some(16)).await?;
    if selected >= 35 {
        let reply = ctrl.terminal_input(&sid, &bid, &[InputPart::Text(" ".into()), InputPart::Key("enter".into())]).await?;
        assert!(reply.payload.bytes_written > 0);
    }
    if selected >= 20 {
        let split = ctrl.session_new_split(&sid, Some(&bid), "right", Some(json!({"command":["/bin/bash"]}))).await?;
        let other = split.payload["block_ids"][0].as_str().ok_or("missing split block")?;
        ctrl.block_close_with_undo(&sid, other, 60).await?;
        assert_eq!(ctrl.client_undo_close().await?.payload.block_id.as_deref(), Some(other));
        assert!(ctrl.session_view(&sid).await?.payload.windows.iter().any(|w| w.find_block(other).is_some()));
    }
    ctrl.session_destroy(&sid).await?;
    assert!(old.session_list().await?.payload.is_empty());
    old.close();
    ctrl.close();
    Ok(())
}

/// Probe only virtual devices on an isolated server. Never open a data
/// stream or access the machine's sound server in this test.
#[tokio::test]
#[ignore = "live: isolated Rex server audio readiness, no sound devices"]
async fn detached_audio_readiness_without_streams() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, _events) = server.connect().await?;
    ctrl.session_bootstrap("all", None, Some(&[]), &[]).await?;
    ctrl.block_creator_list().await?;
    let (sid, _, _) = server.session(&ctrl, "audio metadata").await?;
    ctrl.session_attach(&sid).await?;
    for short in ["microphone", "speaker"] {
        let flavor = format!("com.superlogical.audio.{short}");
        let Some(protocol) = ctrl.audio_protocol(&flavor) else {
            eprintln!("API {}, no {short} provider", ctrl.api_revision());
            continue;
        };
        let created = ctrl.session_new_block(&sid, &flavor, None, None).await?;
        let id = created.payload["block_id"].as_str().ok_or("no audio block ID")?;
        let listed = ctrl.session_list_blocks(&sid).await?.payload;
        let block = listed.blocks.iter().find(|b| b.block_id.as_deref() == Some(id)).ok_or("no audio block")?;
        assert_eq!(block.flavor, flavor);
        let claim = ctrl.session_claim_blocks(&sid, &[id.into()], false).await?;
        let owner = claim.payload["blocks"][0]["owner"].as_str();
        let status = ctrl.audio_status(&sid, id).await?.payload;
        eprintln!(
            "{short} {protocol} listed={} placement={:?} owned={} status={} ready={} backend={} listening={} playing={} problems={:?}",
            block.creator_name,
            block.placement,
            owner == ctrl.client_id(),
            status.flavor,
            status.ready,
            status.backend,
            status.listening,
            status.playing,
            status.problems.iter().map(|p| p.code.as_str()).collect::<Vec<_>>(),
        );
        ctrl.block_close(&sid, id).await?;
    }
    ctrl.session_destroy(&sid).await?;
    ctrl.close();
    Ok(())
}

/// A tab needs an initial block. Check the temporary anchor has exited,
/// and close only that exact block after confirming both placements.
#[tokio::test]
#[ignore = "live: isolated Rex server and disposable shell"]
async fn move_a_running_pane_to_a_new_tab() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, _events) = server.connect().await?;
    for split in [true, false] {
        let (sid, original, pane) = server.session(&ctrl, "Move").await?;
        ctrl.session_attach(&sid).await?;
        ctrl.session_claim_blocks(&sid, std::slice::from_ref(&pane), true).await?;
        let sibling = if split {
            let result = ctrl.session_new_split(&sid, Some(&pane), "down", Some(json!({"command":["/bin/bash"]}))).await?;
            ctrl.session_focus_block(&sid, &pane).await?;
            Some(result.payload["block_ids"][0].as_str().ok_or("Missing sibling ID")?.to_owned())
        } else {
            None
        };
        let pid = ctrl.terminal_process(&sid, &pane).await?.payload.child.ok_or("The original shell did not start")?.pid;
        let shell = json!({"shell":"none","command":["/bin/true"],"exit":{"on_completion":false}});
        let created = ctrl.session_new_window_with_focus(&sid, None, Some(shell), false).await?.payload;
        let new_tab = created["window_id"].as_str().ok_or("Missing new tab ID")?;
        let ids = created["block_ids"].as_array().ok_or("Missing anchor IDs")?;
        assert_eq!(ids.len(), 1);
        let anchor = ids[0].as_str().ok_or("Missing anchor ID")?;
        assert_ne!(anchor, pane);
        assert_ne!(new_tab, original);
        assert!(!anchor.is_empty() && !new_tab.is_empty());
        let exit = timeout(Duration::from_secs(4), async {
            loop {
                let state = ctrl.terminal_process(&sid, anchor).await?.payload;
                if let Some(exit) = state.last_exit {
                    assert!(state.child.is_none());
                    return Ok::<_, RexError>(exit);
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        assert_eq!(exit.exit_code, 0);
        let before = ctrl.session_view(&sid).await?.payload;
        assert_eq!(before.session_id, sid);
        assert_eq!(before.active_window_id.as_ref(), Some(&original));
        assert_eq!(before.find_block(&pane).unwrap().0.window_id, original);
        let destination = before.find_block(anchor).unwrap().0;
        assert_eq!(destination.window_id, new_tab);
        assert_eq!(destination.all_blocks().count(), 1);
        let moved = ctrl.session_move_block(&sid, &pane, anchor, "right").await?.payload;
        let placed = ctrl.session_view(&sid).await?.payload;
        assert_eq!(placed.session_id, sid);
        assert!(placed.revision >= moved["revision"].as_u64().ok_or("Missing move revision")?);
        assert_eq!(placed.find_block(&pane).unwrap().0.window_id, new_tab);
        let destination = placed.find_block(anchor).unwrap().0;
        assert_eq!(destination.window_id, new_tab);
        assert_eq!(destination.all_blocks().count(), 2);
        if let Some(other) = &sibling {
            assert_eq!(placed.find_block(other).unwrap().0.window_id, original);
        }
        assert_eq!(ctrl.terminal_process(&sid, &pane).await?.payload.child.unwrap().pid, pid);
        ctrl.block_close(&sid, anchor).await?;
        ctrl.session_focus_block(&sid, &pane).await?;
        let after = ctrl.session_view(&sid).await?.payload;
        assert_eq!(after.session_id, sid);
        assert_eq!(after.active_window_id.as_deref(), Some(new_tab));
        assert!(after.find_block(anchor).is_none());
        let destination = after.find_block(&pane).unwrap().0;
        assert_eq!(destination.window_id, new_tab);
        assert_eq!(destination.focused_block_id.as_ref(), Some(&pane));
        assert_eq!(destination.all_blocks().count(), 1);
        if let Some(other) = sibling {
            assert_eq!(after.find_block(&other).unwrap().0.window_id, original);
        }
        let shell = ctrl.terminal_process(&sid, &pane).await?.payload;
        assert_eq!(shell.child.unwrap().pid, pid);
        assert!(shell.last_exit.is_none());
    }
    Ok(())
}

/// Read two increasing values from a new stream. A snapshot alone
/// cannot satisfy this check.
async fn counter(server: &Scratch, ctrl: &ControlClient, session: &str, pane: &str, minimum: u32) -> Result<u32> {
    let ticket = ctrl.data_connect(session, pane, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket;
    let mut stream = TerminalDataStream::connect_hello(tokio::net::UnixStream::connect(&server.sock).await?, "localhost", &ticket).await?;
    let value = timeout(Duration::from_secs(5), async {
        let mut buffer = Vec::new();
        let mut first = None;
        let marker = b"REX-COUNT:";
        loop {
            let TerminalStreamFrame::Bytes(bytes) = stream.next_frame().await? else {
                return Err(RexError::Protocol("The counter stream ended early.".into()));
            };
            buffer.extend_from_slice(&bytes);
            let mut latest = minimum;
            for window in buffer.windows(marker.len() + 8) {
                if !window.starts_with(marker) {
                    continue;
                }
                let digits = &window[marker.len()..];
                if !digits.iter().all(u8::is_ascii_digit) {
                    continue;
                }
                let n = digits.iter().fold(0u32, |v, &d| v * 10 + u32::from(d - b'0'));
                latest = latest.max(n);
            }
            if latest > minimum && latest > *first.get_or_insert(latest) {
                return Ok::<u32, RexError>(latest);
            }
            let keep = buffer.len().saturating_sub(marker.len() + 7);
            buffer.drain(..keep);
        }
    })
    .await??;
    stream.close_clean().await;
    Ok(value)
}

#[tokio::test]
#[ignore = "live: two clients on an isolated Rex server"]
async fn two_clients_follow_a_counter_through_transfer_and_undo() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (one, _events_one) = server.connect().await?;
    let (two, _events_two) = server.connect().await?;
    let (from, tab, pane) = server.session(&one, "From").await?;
    let (to, other, sibling) = server.session(&one, "To").await?;
    for client in [&one, &two] {
        client.session_attach(&from).await?;
        client.session_attach(&to).await?;
    }
    let shell = || Some(json!({"shell":"none","command":["/bin/bash"],"cwd":server.dir.join("home")}));
    one.session_new_window_with_focus(&from, None, shell(), false).await?;
    let split = one.session_new_split(&from, Some(&pane), "down", shell()).await?;
    let split_pane = split.payload["block_ids"][0].as_str().ok_or("The split needs an ID.")?;
    one.session_focus_block(&from, &pane).await?;
    one.session_claim_blocks(&from, std::slice::from_ref(&pane), true).await?;
    two.session_claim_blocks(&from, std::slice::from_ref(&pane), false).await?;
    let pid = one.terminal_process(&from, &pane).await?.payload.child.unwrap().pid;
    one.terminal_write(&from, &pane, "i=0; while ((i<1200)); do ((++i)); printf 'REX-COUNT:%08d\\n' \"$i\"; read -r -n 1 -t 0.025 && break; done\n").await?;
    let before = counter(&server, &two, &from, &pane, 0).await?;
    let missing = format!("session:{}", Uuid::new_v4());
    assert!(one.session_transfer_window(&from, &tab, &missing, None, Some(true)).await.is_err());
    let unchanged = two.session_view(&from).await?.payload;
    let (old, _, block) = unchanged.find_block(&pane).unwrap();
    assert_eq!(old.window_id, tab);
    assert_eq!(block.owner.as_deref(), one.client_id());

    let transfer = one.session_transfer_window(&from, &tab, &to, Some(&other), Some(true)).await?.payload;
    for client in [&one, &two] {
        let left = client.session_view(&from).await?.payload;
        let right = client.session_view(&to).await?.payload;
        assert!(left.revision >= transfer.revision && right.revision >= transfer.to_revision);
        assert!(left.find_block(&pane).is_none() && left.find_block(split_pane).is_none());
        let (new, _, _) = right.find_block(&pane).unwrap();
        assert_eq!(new.window_id, tab);
        assert_eq!(new.focused_block_id.as_ref(), Some(&pane));
        assert_eq!(right.find_block(split_pane).unwrap().0.window_id, tab);
        assert_eq!(right.find_block(&sibling).unwrap().0.window_id, other);
        assert_eq!(client.terminal_process(&to, &pane).await?.payload.child.unwrap().pid, pid);
    }
    let moved = counter(&server, &one, &to, &pane, before).await?;
    one.block_close_with_undo(&to, &pane, 60).await?;
    assert!(two.session_view(&to).await?.payload.find_block(&pane).is_none());
    let restored = one.client_undo_close().await?.payload;
    assert_eq!(restored.block_id.as_ref(), Some(&pane));
    let final_view = two.session_view(&to).await?.payload;
    assert_eq!(final_view.find_block(&pane).unwrap().0.window_id, tab);
    assert_eq!(two.terminal_process(&to, &pane).await?.payload.child.unwrap().pid, pid);
    let resumed = counter(&server, &two, &to, &pane, moved).await?;
    assert!(before < moved && moved < resumed);
    Ok(())
}

#[tokio::test]
#[ignore = "live: isolated recursive split and swap"]
async fn split_beside_a_group_and_swap_without_restarting_the_shells() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (ctrl, _events) = server.connect().await?;
    let (sid, tab, pane) = server.session(&ctrl, "Arrange").await?;
    ctrl.session_attach(&sid).await?;
    let options = json!({"shell":"none","command":["/bin/bash"],"cwd":server.dir.join("home")});
    let pair = ctrl.session_new_split(&sid, Some(&pane), "down", Some(options.clone())).await?.payload;
    let root = pair["split_ids"][0].as_str().ok_or("Missing group ID")?;
    let block = json!({"block":{"flavor":"com.superlogical.terminal.shell","options":options}});
    let request = json!({"session_id":sid,"anchor_id":root,"direction":"horizontal","side":"before","ratio":0.3,"focus":true,
        "layout":{"split":{"direction":"vertical","ratio":0.5,"before":block,"after":block}}});
    let intent = ctrl.creation_intent("session.new_split", request)?;
    let created = ctrl.create(&intent).await?.payload;
    let again = ctrl.create(&intent).await?.payload;
    assert_eq!(created["block_ids"], again["block_ids"]);
    let first = created["block_ids"][0].as_str().ok_or("Missing inserted pane")?;
    let second = created["block_ids"][1].as_str().ok_or("Missing inserted sibling")?;
    let view = ctrl.session_view(&sid).await?.payload;
    let (target, layer, _) = view.find_block(first).unwrap();
    assert_eq!(target.window_id, tab);
    assert_eq!(target.all_blocks().count(), 4);
    let boundary = layer.layout.as_ref().unwrap().split.as_ref().unwrap();
    assert_eq!(boundary.direction, SplitDirection::Horizontal);
    assert!((boundary.ratio - 0.3).abs() < 1e-9);
    assert_eq!(boundary.after.split.as_ref().unwrap().split_id, root);
    let inserted = boundary.before.split.as_ref().unwrap();
    assert_eq!(inserted.before.block_id.as_deref(), Some(first));
    assert_eq!(inserted.after.block_id.as_deref(), Some(second));
    let old_pid = ctrl.terminal_process(&sid, &pane).await?.payload.child.unwrap().pid;
    let new_pid = ctrl.terminal_process(&sid, first).await?.payload.child.unwrap().pid;
    ctrl.session_swap_blocks(&sid, &pane, first).await?;
    let after = ctrl.session_view(&sid).await?.payload;
    let swapped = after.find_block(&pane).unwrap().1.layout.as_ref().unwrap().split.as_ref().unwrap();
    assert_eq!(swapped.before.split.as_ref().unwrap().before.block_id.as_ref(), Some(&pane));
    assert_eq!(swapped.after.split.as_ref().unwrap().before.block_id.as_deref(), Some(first));
    assert_eq!(ctrl.terminal_process(&sid, &pane).await?.payload.child.unwrap().pid, old_pid);
    assert_eq!(ctrl.terminal_process(&sid, first).await?.payload.child.unwrap().pid, new_pid);
    Ok(())
}

#[tokio::test]
#[ignore = "live: two isolated clients share the setup block"]
async fn two_clients_share_onboarding_steps_and_clear_the_last_page() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let (writer, mut changes) = server.connect().await?;
    let (viewer, mut notices) = server.connect().await?;
    let request = json!({"initial_windows":[{"layout":{"block":{"flavor":"com.superlogical.onboarding.onboarding"}}}]});
    let created = writer.call_raw("session.create", Some(request)).await?.payload;
    let sid = created["session_id"].as_str().ok_or("missing setup session")?;
    let id = created["initial_windows"][0]["block_ids"][0].as_str().ok_or("missing setup block")?;
    writer.session_attach(sid).await?;
    viewer.session_attach(sid).await?;
    assert_eq!(viewer.onboarding_state(sid, id).await?.payload, json!({"generation":0}));
    let mut before = 0;
    for (step, generation) in [("", 0), ("styling", 1), ("styling", 1), ("integrations", 2), ("migrate", 3), ("devices", 4), ("finish", 5), ("", 6), ("welcome", 7)] {
        let mut expected = json!({"generation":generation});
        if !step.is_empty() {
            expected["step"] = json!(step);
        }
        assert_eq!(writer.onboarding_set_step(sid, id, step).await?.payload, expected);
        if generation > before {
            for events in [&mut changes, &mut notices] {
                let update = event(events, |e| {
                    matches!(e, ControlEvent::BlockEvent { session_id, block_id, creator_name, name, .. }
                    if session_id == sid && block_id == id && creator_name == "com.superlogical.onboarding" && name == "step_changed")
                })
                .await?;
                let ControlEvent::BlockEvent { payload, .. } = update else { unreachable!() };
                assert_eq!(payload, expected);
            }
        }
        before = generation;
        assert_eq!(viewer.onboarding_state(sid, id).await?.payload, expected);
    }
    writer.session_destroy(sid).await?;
    writer.close();
    viewer.close();
    Ok(())
}
