use super::*;
use crate::{otalk_tabs::MigrationAnchor, ui::client_tests::Desk};
use olo_kit::lint::{drawn, until_drawn};
use olo_rex_client::{KeymapDiagnostic, SessionSummary};

fn stamp(generation: u64, hash: &str) -> KeymapConfigInfo {
    KeymapConfigInfo { path: "/inert/config.lua".into(), instance_id: "first".into(), exists: true, hash: hash.into(), generation }
}

#[test]
fn only_a_confirmed_change_to_the_original_configuration_counts() {
    let old = stamp(8, "old");
    let new = stamp(9, "new");
    let ack = Receipt::read(&json!({"generation":9,"diagnostics":[]}), 8).unwrap();
    assert_eq!(ack.status(&old, &new, true, false), Status::Loaded);
    assert_eq!(ack.status(&old, &old, true, false), Status::Unavailable);
    assert_eq!(ack.status(&old, &new, false, false), Status::Unavailable);
    assert_eq!(ack.status(&old, &stamp(9, "old"), true, false), Status::Unchanged);
    assert_eq!(ack.status(&old, &new, true, true), Status::Problems);
    assert_eq!(ack.status(&old, &stamp(10, "newer"), true, false), Status::Unavailable);
    let issue = Receipt::read(&json!({"generation":9,"diagnostics":[{"message":"private path"}]}), 8).unwrap();
    assert_eq!(issue.status(&old, &new, true, false).event(), "migration:problems");
    assert!(Receipt::read(&json!({"generation":7,"diagnostics":[]}), 8).is_none());
    assert!(Receipt::read(&json!({"generation":9}), 8).is_none());
    for replacement in [
        KeymapConfigInfo { instance_id: "other".into(), ..new.clone() },
        KeymapConfigInfo { path: "/other/config.lua".into(), ..new.clone() },
        KeymapConfigInfo { hash: String::new(), ..new.clone() },
        KeymapConfigInfo { exists: false, ..new.clone() },
    ] {
        assert_eq!(ack.status(&old, &replacement, true, false), Status::Unavailable);
    }
    assert_eq!(ack.status(&KeymapConfigInfo { exists: false, ..old }, &new, true, false), Status::Loaded);
}

fn status(desk: &Desk) -> Option<Status> {
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.migration_review.last).unwrap())
}

fn click(desk: &Desk, action: fn(&mut RexWindow, &mut Cx<RexWindow>) -> Result<(), String>) -> Result<(), String> {
    drawn(&desk.window, move |cx| cx.update_main_view(action).unwrap())
}

async fn settled(desk: &Desk) -> Option<Status> {
    loop {
        let state = status(desk);
        if state != Some(Status::Checking) {
            return state;
        }
        tokio::task::yield_now().await;
    }
}

#[test]
fn a_review_requires_a_click_and_retires_with_its_workspace() {
    let Some(desk) = Desk::open_otalk("ui::migration_review::tests::a_review_requires_a_click_and_retires_with_its_workspace") else { return };
    olo_xdg::experimental::set_otalk_enabled(true);
    let hub = &desk.hub;
    let (key, mut requests) = hub.rt.block_on(MigrationAnchor::review_fixture(hub));
    {
        let mut st = hub.state.lock().unwrap();
        st.host_order = vec![LOCAL.into()];
        let host = st.hosts.get_mut(LOCAL).unwrap();
        host.session_summaries.push(SessionSummary { session_id: key.session_id.clone(), label: "Setup".into() });
        host.keymap_config = Some(stamp(1, "before"));
    }
    handle_hub_notice(HubNotice::StateChanged);
    let session = key.session_id.clone();
    let owner = drawn(&desk.window, move |cx| {
        cx.headless_active(true);
        cx.update_main_view(move |v: &mut RexWindow, cx| {
            v.message(WinMsg::SelectSession(LOCAL.into(), session), cx);
            v.id
        })
        .unwrap()
    });
    until_drawn(&desk.window, "the original pane", move |v: &mut RexWindow, _| v.window_active && wins().map[&v.id].selection.terminal);
    assert_eq!(status(&desk), Some(Status::Idle));
    let anchor = MigrationAnchor::capture(hub, &key, owner).unwrap();
    let review = begin(owner, &key).unwrap();
    // The separate prompt picker has focus when the split arrives.
    drawn(&desk.window, |cx| cx.headless_active(false));
    until_drawn(&desk.window, "focus on the picker", |v: &mut RexWindow, _| !v.window_active && !wins().map[&v.id].selection.active);
    let (ticket, mut session) = hub.rt.block_on(anchor.review_receipt(hub, &mut requests));
    let mut wrong = ticket.clone();
    wrong.key.session_id = "a different session".into();
    assert!(review.opened(&wrong).is_err());
    review.opened(&ticket).unwrap();
    assert!(review.clone().opened(&ticket).is_err());
    assert_eq!(status(&desk), Some(Status::Waiting));
    assert_eq!(click(&desk, reload).unwrap_err(), LOST);
    assert_eq!(click(&desk, return_to_setup).unwrap_err(), LOST);
    assert!(requests.try_recv().is_err());
    drawn(&desk.window, |cx| cx.headless_active(true));
    until_drawn(&desk.window, "focus back on the original workspace", |v: &mut RexWindow, _| v.window_active && wins().map[&v.id].selection.active);
    assert_eq!(status(&desk), Some(Status::Waiting));
    assert_eq!(click(&desk, reload).unwrap_err(), WAIT);
    assert!(requests.try_recv().is_err());
    // Opening the pane does not authorize a reload, even after the
    // window has received the session snapshot.
    session.windows[0].focused_block_id = Some(key.block_id.clone());
    hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().sessions.insert(key.session_id.clone(), session.clone());
    handle_hub_notice(HubNotice::StateChanged);
    until_drawn(&desk.window, "both panes", |v: &mut RexWindow, _| v.migration_review.active.as_ref().is_some_and(|r| r.seen));
    assert_eq!(status(&desk), Some(Status::Waiting));
    olo_xdg::experimental::set_otalk_enabled(false);
    assert_eq!(click(&desk, reload).unwrap_err(), LOST);
    olo_xdg::experimental::set_otalk_enabled(true);
    assert!(requests.try_recv().is_err());
    hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), async {
            click(&desk, reload).unwrap();
            assert_eq!(click(&desk, reload).unwrap_err(), WAIT);
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "session.view");
            assert_eq!(request["payload"]["session_id"], key.session_id);
            reply.send(json!(&session)).unwrap();
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "server.config_reload");
            reply.send(json!({"generation":2,"diagnostics":[]})).unwrap();
            assert_eq!(settled(&desk).await, Some(Status::Unavailable));
            hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().keymap_config = Some(stamp(2, "after"));
            handle_hub_notice(HubNotice::StateChanged);
            assert_eq!(status(&desk), Some(Status::Loaded));
            // The person has already focused the original pane. Return
            // checks the server and emits setup:migrate without changing focus.
            click(&desk, return_to_setup).unwrap();
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "session.view");
            reply.send(json!(&session)).unwrap();
            assert_eq!(settled(&desk).await, Some(Status::Loaded));
            assert!(requests.try_recv().is_err());
            hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().keymap_diagnostics.push(KeymapDiagnostic { message: "private".into(), ..Default::default() });
            handle_hub_notice(HubNotice::StateChanged);
            assert_eq!(status(&desk), Some(Status::Problems));
            // A block on this socket can belong to another account.
            click(&desk, reload).unwrap();
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "session.view");
            let mut moved = session.clone();
            moved.windows[0].layers[0].blocks[1].host_id = "other-account".into();
            reply.send(json!(moved)).unwrap();
            assert_eq!(settled(&desk).await, Some(Status::Failed));
            assert!(requests.try_recv().is_err());
            click(&desk, reload).unwrap();
            let (request, reply) = requests.recv().await.unwrap();
            assert_eq!(request["method"], "session.view");
            let (next, mut others) = hub.test_requests_at(Some(31)).await;
            hub.state.lock().unwrap().hosts.get_mut(LOCAL).unwrap().control = Some(next);
            handle_hub_notice(HubNotice::StateChanged);
            assert_eq!(status(&desk), Some(Status::Idle));
            let _ = reply.send(json!(session));
            tokio::task::yield_now().await;
            assert_eq!(click(&desk, return_to_setup).unwrap_err(), LOST);
            assert!(requests.try_recv().is_err());
            assert!(others.try_recv().is_err());
        })
        .await
        .unwrap();
    });
}
