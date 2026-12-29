use super::*;
use crate::ProgramOrigin;
use crate::subagents::DesktopPolicy;
use olo_rex_client::{ClientPerformRequested, ProcessInfo};

fn command(pid: u32, name: &str) -> ProcessInfo {
    ProcessInfo { pid, user_id: 1001, name: name.into(), ..Default::default() }
}

fn panel(hub: &RexHub, control: &ControlClient, local: bool) -> (BlockKey, ClientPerformRequested, Arc<Mutex<BlockRuntime>>) {
    let key = files::install_test_pane(hub, control.clone());
    let mut state = hub.state.lock().unwrap();
    let host = state.hosts.get_mut("work").unwrap();
    host.is_local = local;
    let session = host.sessions.get_mut("S").unwrap();
    session.label = "Studio".into();
    let layer = &mut session.windows[0].layers[0];
    layer.blocks.push(BlockInfo { block_id: "other".into(), ..layer.blocks[0].clone() });
    layer.layout = Some(
        serde_json::from_value(json!({
            "split":{"split_id":"both","ratio":0.5,"direction":"horizontal","before":{"block_id":"B"},"after":{"block_id":"other"}}
        }))
        .unwrap(),
    );
    let mut entry = child_of("work", "B", "");
    entry.session_id = "S".into();
    entry.window_id = "W".into();
    entry.exited_at = None;
    entry.desktop_policy = DesktopPolicy::Inherit;
    state.subagents.entries = vec![entry];
    state.visible_panes.insert(crate::ui::WinId(1), BlockKey { block_id: "other".into(), ..key.clone() });
    let pane = state.blocks[&key].clone();
    let mut policy = state.settings.policy_for_host("work", local);
    policy.allow_ui_remote_control = true;
    state.settings.host_policies.insert("work".into(), policy);
    drop(state);
    {
        let mut block = pane.lock().unwrap();
        block.data_connected = true;
        block.input_ready = true;
        block.title = "Untrusted title".into();
        block.process = Some(TerminalProcessSnapshot { child: Some(command(10, "sh")), foreground: Some(command(42, "codex")), ..Default::default() });
    }
    let mut req = ClientPerformRequested {
        action: "olo.ui".into(),
        session_id: Some("S".into()),
        block_id: Some("B".into()),
        args: Some(json!({"pid":42, "session_id":"elsewhere", "block_id":"other", "label":"Untrusted label"})),
        ..Default::default()
    };
    req.requester.principal.pid = Some(88);
    (key, req, pane)
}

#[test]
fn a_native_client_cannot_accept_a_panel_even_with_the_ui_grant() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (control, _requests) = hub.test_requests().await;
        let (_, req, _) = panel(&hub, &control, true);
        assert!(hub.inner.program_origin(&control, "work", &req, true).await.is_err());
    });
}

#[test]
fn only_a_visible_terminal_can_open_a_panel_and_an_existing_panel_can_close_in_the_background() {
    let test = "hub::tests::program_panels::only_a_visible_terminal_can_open_a_panel_and_an_existing_panel_can_close_in_the_background";
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture(test) else { return };
    hub.rt.block_on(async {
        for local in [false, true] {
            let (control, _requests) = hub.test_requests().await;
            let (other, _previous) = hub.test_requests().await;
            let (_, req, pane) = panel(&hub, &control, local);
            let open = || hub.inner.program_origin(&control, "work", &req, true);
            assert!(hub.inner.program_origin(&other, "work", &req, true).await.is_err());
            for bad in [
                ClientPerformRequested { session_id: None, ..req.clone() },
                ClientPerformRequested { block_id: None, ..req.clone() },
                ClientPerformRequested { session_id: Some("other".into()), ..req.clone() },
                ClientPerformRequested { block_id: Some("B ".into()), ..req.clone() },
                ClientPerformRequested { action: "olo.open".into(), ..req.clone() },
            ] {
                assert!(hub.inner.program_origin(&control, "work", &bad, false).await.is_err());
            }
            {
                let mut state = hub.state.lock().unwrap();
                let policy = state.settings.host_policies.get_mut("work").unwrap();
                policy.allow_remote_control = true;
                policy.allow_ui_remote_control = false;
            }
            assert!(open().await.is_err());
            hub.state.lock().unwrap().settings.host_policies.get_mut("work").unwrap().allow_ui_remote_control = true;
            hub.state.lock().unwrap().subagents.entries[0].desktop_policy = DesktopPolicy::None;
            assert!(open().await.err().unwrap().contains("--desktop none"));
            hub.state.lock().unwrap().subagents.entries[0].desktop_policy = DesktopPolicy::Inherit;
            hub.state.lock().unwrap().subagents.entries[0].session_id = "previous".into();
            assert!(open().await.is_err(), "a child with this block ID belongs to another session");
            hub.state.lock().unwrap().subagents.entries[0].session_id = "S".into();
            let active = open().await.unwrap();
            assert_eq!(active.label(), if local { "local · Studio · codex · PID 42" } else { "work · Studio · codex · PID 42" });
            let delayed = open();
            hub.state.lock().unwrap().hosts.get_mut("work").unwrap().sessions.get_mut("S").unwrap().windows[0].tiled_zoomed_block_id = Some("other".into());
            assert!(delayed.await.is_err(), "the other split took the whole grid");
            assert!(open().await.is_err());
            assert!(!active.visible());
            assert!(active.current());
            hub.state.lock().unwrap().visible_panes.clear();
            let next = hub.inner.program_origin(&control, "work", &req, false).await.unwrap();
            assert!(active.same(&next));
            files::presentation(&mut pane.lock().unwrap(), false);
            assert!(!active.current());
            assert!(hub.inner.program_origin(&control, "work", &req, false).await.is_err());
        }
    });
}

#[test]
fn program_panel_labels_distinguish_two_python_panes_even_when_shortened() {
    use olo_kit::{FontWeight, style};

    let test = "hub::tests::program_panels::program_panel_labels_distinguish_two_python_panes_even_when_shortened";
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture(test) else { return };
    hub.rt.block_on(async {
        let (control, _requests) = hub.test_requests().await;
        let (key, req, first) = panel(&hub, &control, true);
        let other = ClientPerformRequested { block_id: Some("other".into()), ..req.clone() };
        let second = {
            let mut state = hub.state.lock().unwrap();
            let mut entry = state.subagents.entries[0].clone();
            entry.id = "sa-000002".into();
            entry.block_id = "other".into();
            state.subagents.entries.push(entry);
            let pane = Arc::new(Mutex::new(BlockRuntime::new(80, 24, &state.active_theme())));
            state.blocks.insert(BlockKey { block_id: "other".into(), ..key }, pane.clone());
            pane
        };
        let open = |req: &ClientPerformRequested| hub.inner.program_origin(&control, "work", req, true);
        for (pane, pid) in [(&first, 1200001), (&second, 2200001)] {
            let mut block = pane.lock().unwrap();
            block.data_connected = true;
            block.input_ready = true;
            block.process = Some(TerminalProcessSnapshot { child: Some(command(pid, "python3")), foreground: Some(command(88, "olo")), ..Default::default() });
        }
        let a = open(&req).await.unwrap();
        let b = open(&other).await.unwrap();
        assert!(!a.same(&b));
        assert_eq!(a.label(), "local · Studio · python3 · PID 1200001");
        assert_eq!(b.label(), "local · Studio · python3 · PID 2200001");

        let long = "W".repeat(300);
        {
            let mut state = hub.state.lock().unwrap();
            let host = state.hosts.get_mut("work").unwrap();
            host.sessions.get_mut("S").unwrap().label = format!("Studio\u{061c}\u{202e}·\n\u{2069}{long}");
        }
        for (pane, request, pid) in [(&first, &req, 1200001), (&second, &other, 2200001)] {
            let name = format!("python3\u{200f}\u{2066}\u{feff}\t{long}");
            pane.lock().unwrap().process.as_mut().unwrap().child = Some(command(pid, &name));
            let panel = open(request).await.unwrap();
            let label = panel.label();
            let parts: Vec<_> = label.split(" · ").collect();
            assert_eq!(parts.len(), 4);
            assert_eq!(parts[0], "local");
            assert_eq!(parts[1].trim_end_matches('W'), "Studio ");
            assert_eq!(parts[2].trim_end_matches('W'), "python3 ");
            assert!(parts[1].len() <= 60 && parts[2].len() <= 60);
            assert_eq!(parts[3], format!("PID {pid}"));
            let (shown, _) = style::fit_name_width(label, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), 220.);
            assert!(shown.contains('…') && shown.ends_with(pid.to_string().as_str()), "{shown}");
        }
    });
}

#[test]
fn a_program_panel_follows_the_agent_through_helpers_and_never_reopens_after_exit() {
    let test = "hub::tests::program_panels::a_program_panel_follows_the_agent_through_helpers_and_never_reopens_after_exit";
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture(test) else { return };
    hub.rt.block_on(async {
        let (control, _requests) = hub.test_requests().await;
        let (_, mut req, pane) = panel(&hub, &control, false);
        let original = hub.inner.program_origin(&control, "work", &req, true).await.unwrap();
        let change = |seq, foreground, ancestors| pane.lock().unwrap().foreground_changed(seq, &json!({"foreground":foreground, "ancestors":ancestors}));
        change(4, command(99, "olo"), vec![command(42, "codex"), command(10, "sh")]);
        req.requester.principal.pid = Some(99);
        let followup = hub.inner.program_origin(&control, "work", &req, false).await.unwrap();
        assert!(original.same(&followup));
        assert_eq!(original.label(), followup.label());
        change(3, command(10, "sh"), vec![]);
        pane.lock().unwrap().restore_terminal(GhosttyTerminal::new(80, 24).unwrap()).unwrap();
        assert!(original.same(&followup), "a data reconnect keeps control and program");
        let waiting = original.ended();
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("ended before the process change"),
            _ = std::future::ready(()) => {}
        }
        // No ancestor list accompanies the shell taking over the terminal.
        pane.lock().unwrap().foreground_changed(5, &json!({"foreground":command(10, "sh")}));
        change(6, command(42, "codex"), vec![]);
        tokio::time::timeout(Duration::from_secs(3), waiting).await.expect("process exit did not wake the panel");
        let fresh = hub.inner.program_origin(&control, "work", &req, true).await.unwrap();
        assert!(!original.current());
        assert!(!original.same(&fresh), "reusing a process ID cannot revive a closed panel");
        pane.lock().unwrap().metadata_event(7, "child_exited", &json!({"exit_code":0}));
        assert!(!fresh.current());
    });
}

#[test]
fn program_panels_end_on_removal_disconnect_or_permission_loss() {
    let test = "hub::tests::program_panels::program_panels_end_on_removal_disconnect_or_permission_loss";
    let Some(hub) = crate::ui::workspace_actions::transfer_fixture(test) else { return };
    hub.rt.block_on(async {
        for event in ["policy", "host", "pane", "exit", "child", "disconnect"] {
            let (control, _requests) = hub.test_requests().await;
            let (key, req, pane) = panel(&hub, &control, false);
            let origin: ProgramOrigin = hub.inner.program_origin(&control, "work", &req, true).await.unwrap();
            let delayed = hub.inner.program_origin(&control, "work", &req, true);
            let waiting = origin.ended();
            tokio::pin!(waiting);
            tokio::select! {
                biased;
                _ = &mut waiting => panic!("closed before {event}"),
                _ = std::future::ready(()) => {}
            }
            match event {
                "policy" => {
                    let mut state = hub.state.lock().unwrap();
                    let calls = &mut state.hosts.get_mut("work").unwrap().client_calls;
                    calls.follow_policy(Default::default());
                    calls.follow_policy(crate::settings::HostBridgePolicy { allow_ui_remote_control: true, ..Default::default() });
                }
                "host" => hub.state.lock().unwrap().hosts.get_mut("work").unwrap().clear_protocol(),
                "pane" => hub.state.lock().unwrap().retain_blocks(|k| k != &key),
                "exit" => {
                    pane.lock().unwrap().inline(InlineApc::ChildExited { exit_code: 0 }, None).unwrap();
                }
                "child" => {
                    let mut guard = hub.state.lock().unwrap();
                    let state = &mut *guard;
                    state.subagents.entries[0].exited_at = Some(1);
                    state.hosts.get_mut("work").unwrap().client_calls.program_panels.agents(&state.subagents);
                }
                "disconnect" => control.close(),
                _ => unreachable!(),
            }
            tokio::time::timeout(Duration::from_secs(3), waiting).await.unwrap_or_else(|_| panic!("did not wake for {event}"));
            assert!(!origin.current(), "{event}");
            assert!(delayed.await.is_err(), "{event} during policy lookup");
        }
    });
}
