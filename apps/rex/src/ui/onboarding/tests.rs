use super::*;
use olo_rex_client::WindowView;

fn step(generation: u64, page: Page) -> Step {
    Step { generation, page }
}

#[test]
fn a_dismissed_setup_never_redirects_a_server_step_or_an_unknown_page() {
    let mut guide = Guide::default();
    assert_eq!(guide.entry(), "welcome");
    guide.remember("migrate");
    assert_eq!(guide.entry(), "migrate");
    assert_eq!(guide.mirror.show("welcome"), Some("welcome"));
    assert_eq!(guide.mirror.frame("welcome"), (false, None));
    for invalid in ["", "open", "permissions", "client.agents.setup", "setup:devices"] {
        guide.remember(invalid);
        assert_eq!(guide.entry(), "welcome");
    }
}

#[test]
fn an_empty_step_means_welcome_only_on_a_fresh_visit() {
    let fresh = Step::read(&json!({"generation":0})).unwrap();
    assert_eq!(fresh, step(0, "welcome"));
    let mut state = Steps::default();
    assert!(state.accept(fresh));
    state.writing = state.edit("", false);
    assert_eq!(state.writing, Some(""));
    assert_eq!(state.finish(Some(fresh)), None);
    assert_eq!(state.latest, Some(step(0, "")));
    assert!(!state.accept(fresh));
    assert!(state.accept(step(1, "styling")));
    assert_eq!(Step::read(&json!({"generation":6})), Some(step(6, "")));
    assert_eq!(Step::read(&json!({"generation":7,"step":"welcome"})), Some(step(7, "welcome")));
    assert_eq!(Step::read(&json!({"generation":8,"step":"unrecognized"})), Some(step(8, "")));
    assert_eq!(Step::read(&json!({"step":"welcome"})), None);
    assert_eq!(Step::read(&json!({"generation":-1,"step":"migrate"})), None);
}

#[test]
fn a_later_client_step_wins_over_delayed_reads_and_writes() {
    let mut state = Steps::default();
    assert!(state.accept(step(4, "styling")));
    assert_eq!(state.finish(Some(step(2, "welcome"))), None);
    assert_eq!(state.latest, Some(step(4, "styling")));
    assert_eq!(state.edit("styling", false), None);
    state.writing = state.edit("integrations", false);
    assert_eq!(state.edit("migrate", true), None);
    assert_eq!(state.edit("devices", true), None);
    assert!(state.accept(step(5, "integrations")));
    assert_eq!(state.finish(Some(step(5, "integrations"))), Some("devices"));
    state.writing = Some("devices");
    assert_eq!(state.edit("finish", true), None);
    assert!(state.accept(step(7, "")));
    assert_eq!(state.finish(Some(step(6, "devices"))), None);
    assert_eq!(state.latest, Some(step(7, "")));
    assert!(!state.accept(step(7, "welcome")));
    assert!(state.queued.is_none());
}

#[test]
fn a_new_step_during_a_read_retires_the_older_queued_choice() {
    let mut state = Steps::default();
    assert!(state.accept(step(2, "integrations")));
    assert_eq!(state.edit("migrate", true), None);
    let newer = step(3, "devices");
    assert!(state.accept(newer));
    assert_eq!(state.finish(Some(newer)), None);
    assert_eq!(state.latest, Some(newer));
    assert_eq!(state.edit("finish", true), None);
    assert_eq!(state.finish(Some(newer)), Some("finish"));
}

#[test]
fn applying_the_latest_remote_page_never_echoes_back_as_an_edit() {
    let mut vm = Mirror::default();
    assert_eq!(vm.frame(""), (true, None));
    assert_eq!(vm.show("styling"), Some("styling"));
    assert_eq!(vm.frame(""), (false, None));
    assert_eq!(vm.show("integrations"), None);
    assert_eq!(vm.show("devices"), None);
    assert_eq!(vm.frame("styling"), (false, Some("devices")));
    assert_eq!(vm.frame("devices"), (false, None));
    assert_eq!(vm.frame("devices"), (false, None));
    assert_eq!(vm.frame("finish"), (true, None));
    assert_eq!(vm.show(""), Some(""));
    assert_eq!(vm.frame(""), (false, None));
}

fn session() -> SessionView {
    serde_json::from_value(json!({
        "session_id":"s","revision":1,"active_window_id":"w",
        "windows":[{"window_id":"w","focused_block_id":"guide","layers":[{"kind":"tiled","layer_id":"tile",
            "blocks":[{"block_id":"guide","creator_name":CREATOR,"flavor":"com.superlogical.onboarding.onboarding"},
                      {"block_id":"shell","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell"}],
            "layout":{"split":{"split_id":"split","direction":"horizontal","ratio":0.5,
                       "before":{"block_id":"guide"},"after":{"block_id":"shell"}}}
        }]}]
    }))
    .unwrap()
}

#[test]
fn setup_rpcs_follow_the_focused_block_and_never_cross_a_reconnect() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (control, mut requests) = hub.test_requests_at(Some(31)).await;
            let (next, mut after) = hub.test_requests_at(Some(75)).await;
            let view = session();
            let mut host = crate::hub::HostRuntime::test_connected("local", [("s".into(), view.clone())].into());
            host.control = Some(control);
            hub.state.lock().unwrap().hosts.insert("local".into(), host);
            let first = Target::selected(&hub, "local", &view, false).unwrap();
            let mut guide =
                Guide { visit: Some(Visit { target: Arc::new(Target::selected(&hub, "local", &view, false).unwrap()), steps: Steps::default(), request: None, refresh: false }), ..Default::default() };
            let draw: embedded::DrawPane = |_, _, _| None;
            assert!(guide.content("terminal", draw).is_none());
            let content = guide.content("setup", draw).unwrap();
            assert!(content.owner.upgrade().unwrap().current(&hub));
            let (reply, _) = tokio::join!(first.request(&hub, None), async {
                let (r, reply) = requests.recv().await.unwrap();
                assert_eq!(r["method"], "com.superlogical.onboarding.state");
                assert_eq!(r["payload"], json!({"session_id":"s","block_id":"guide"}));
                reply.send(json!({"generation":0})).unwrap();
            });
            assert_eq!(reply, Some(step(0, "welcome")));
            let (reply, _) = tokio::join!(first.request(&hub, Some("styling")), async {
                let (r, reply) = requests.recv().await.unwrap();
                assert_eq!(r["method"], "com.superlogical.onboarding.set_step");
                assert_eq!(r["payload"], json!({"session_id":"s","block_id":"guide","args":{"step":"styling"}}));
                reply.send(json!({"generation":1,"step":"styling"})).unwrap();
            });
            assert_eq!(reply, Some(step(1, "styling")));
            let pinned = Target::selected(&hub, "local", &view, true).unwrap();
            {
                let mut state = hub.state.lock().unwrap();
                let view = state.hosts.get_mut("local").unwrap().sessions.get_mut("s").unwrap();
                view.windows.push(WindowView { window_id: "other".into(), ..Default::default() });
                view.active_window_id = Some("other".into());
            }
            assert!(pinned.current(&hub));
            assert!(!content.owner.upgrade().unwrap().current(&hub));
            assert_eq!(first.request(&hub, Some("migrate")).await, None);
            let mut shell = session();
            shell.windows[0].focused_block_id = Some("shell".into());
            assert!(Target::selected(&hub, "local", &shell, false).is_none());
            {
                let mut state = hub.state.lock().unwrap();
                let host = state.hosts.get_mut("local").unwrap();
                host.sessions.insert("s".into(), view.clone());
                host.control = Some(next);
            }
            assert!(!first.same(&Target::selected(&hub, "local", &view, false).unwrap()));
            assert!(!content.owner.upgrade().unwrap().current(&hub));
            guide.visit = None;
            assert!(content.owner.upgrade().is_none());
            assert!(guide.content("setup", draw).is_none());
            assert_eq!(first.request(&hub, Some("finish")).await, None);
            assert!(requests.try_recv().is_err() && after.try_recv().is_err());
        })
        .await
        .unwrap();
    });
}

#[path = "pending.rs"]
mod pending;
