//! Exercise the guide with a real workspace and delayed replies on an
//! in-memory control connection. No program or terminal has to run.
use super::*;
use crate::ui::client_tests::Desk;
use olo_kit::lint::drawn;
use olo_rex_client::SessionSummary;

type Reply = tokio::sync::oneshot::Sender<Value>;
type Requests = tokio::sync::mpsc::UnboundedReceiver<(Value, Reply)>;

fn edit(desk: &Desk, page: Page) {
    drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.presentation.guide.frame(page, true, cx)).unwrap());
}

async fn expect(peer: &mut Requests, page: Option<Page>) -> Reply {
    let (request, reply) = peer.recv().await.unwrap();
    let method = if page.is_some() { "set_step" } else { "state" };
    assert_eq!(request["method"], format!("{CREATOR}.{method}"));
    let mut payload = json!({"session_id":"s","block_id":"guide"});
    if let Some(step) = page {
        payload["args"] = json!({"step":step});
    }
    assert_eq!(request["payload"], payload);
    reply
}

async fn settled(desk: &Desk, target: Step) {
    loop {
        let ready = drawn(&desk.window, move |cx| {
            cx.update_main_view(|v: &mut RexWindow, _| v.presentation.guide.visit.as_ref().is_some_and(|visit| visit.request.is_none() && visit.steps.latest == Some(target))).unwrap()
        });
        if ready {
            break;
        }
        tokio::task::yield_now().await;
    }
}

async fn start(desk: &Desk) -> (ControlClient, Requests) {
    let (ctrl, mut peer) = desk.hub.test_requests_at(Some(31)).await;
    let mut page = session();
    let layer = &mut page.windows[0].layers[0];
    layer.blocks.truncate(1);
    layer.blocks[0].owner = ctrl.client_id().map(str::to_owned);
    layer.layout = Some(serde_json::from_value(json!({"block_id":"guide"})).unwrap());
    let mut host = crate::hub::HostRuntime::test_connected("local", [("s".into(), page)].into());
    host.control = Some(ctrl.clone());
    host.is_local = true;
    host.session_summaries.push(SessionSummary { session_id: "s".into(), label: "Setup".into() });
    {
        let mut st = desk.hub.state.lock().unwrap();
        st.host_order = vec!["local".into()];
        st.hosts.insert("local".into(), host);
    }
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession("local".into(), "s".into()), cx)).unwrap());
    expect(&mut peer, None).await.send(json!({"generation":0})).unwrap();
    settled(desk, step(0, "welcome")).await;
    edit(desk, "welcome");
    (ctrl, peer)
}

#[test]
fn a_gap_requires_a_fresh_read_before_the_next_queued_step() {
    let Some(desk) = Desk::open_otalk("ui::onboarding::tests::pending::a_gap_requires_a_fresh_read_before_the_next_queued_step") else { return };
    desk.hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), async {
            let (ctrl, mut peer) = start(&desk).await;
            edit(&desk, "styling");
            let reply = expect(&mut peer, Some("styling")).await;
            edit(&desk, "integrations");
            lost("local", &ctrl);
            drawn(&desk.window, |_| ());
            reply.send(json!({"generation":1,"step":"styling"})).unwrap();
            // A second client changed pages while the event was missing.
            expect(&mut peer, None).await.send(json!({"generation":2,"step":"devices"})).unwrap();
            settled(&desk, step(2, "devices")).await;
            edit(&desk, "devices");
            assert!(peer.try_recv().is_err());

            // The same generation confirms that our queued step is still current.
            edit(&desk, "migrate");
            let reply = expect(&mut peer, Some("migrate")).await;
            edit(&desk, "finish");
            let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "guide".into() };
            changed(key, &ctrl, None);
            drawn(&desk.window, |_| ());
            reply.send(json!({"generation":3,"step":"migrate"})).unwrap();
            expect(&mut peer, None).await.send(json!({"generation":3,"step":"migrate"})).unwrap();
            expect(&mut peer, Some("finish")).await.send(json!({"generation":4,"step":"finish"})).unwrap();
            settled(&desk, step(4, "finish")).await;
            assert!(peer.try_recv().is_err());
        })
        .await
        .unwrap();
    });
}

#[test]
fn a_disconnected_guide_cannot_send_queued_steps_to_a_replacement_connection() {
    let name = "ui::onboarding::tests::pending::a_disconnected_guide_cannot_send_queued_steps_to_a_replacement_connection";
    let Some(desk) = Desk::open_otalk(name) else { return };
    desk.hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), async {
            let (ctrl, mut peer) = start(&desk).await;
            edit(&desk, "styling");
            let _pending = expect(&mut peer, Some("styling")).await;
            edit(&desk, "integrations");
            let old = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.presentation.guide.visit.as_ref().unwrap().target.clone()).unwrap());
            let (next, mut fresh) = desk.hub.test_requests_at(Some(31)).await;
            ctrl.close();
            ctrl.disconnected().await;
            desk.hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = Some(next);
            handle_hub_notice(HubNotice::StateChanged);
            let reply = expect(&mut fresh, None).await;
            edit(&desk, "");
            reply.send(json!({"generation":2,"step":"devices"})).unwrap();
            settled(&desk, step(2, "devices")).await;
            edit(&desk, "devices");
            drawn(&desk.window, move |cx| {
                cx.update_main_view(|v: &mut RexWindow, cx| {
                    v.presentation.guide.receive(Message(Update::Answer(old, Some(step(9, "finish")))), cx);
                })
                .unwrap()
            });
            assert!(peer.try_recv().is_err() && fresh.try_recv().is_err());
            edit(&desk, "migrate");
            expect(&mut fresh, Some("migrate")).await.send(json!({"generation":3,"step":"migrate"})).unwrap();
            settled(&desk, step(3, "migrate")).await;
            assert!(fresh.try_recv().is_err());
        })
        .await
        .unwrap();
    });
}
