use super::*;
use std::time::Duration;

#[path = "../../../../../crates/rex/tests/scratch/mod.rs"]
mod scratch;

#[test]
#[ignore = "uses the pinned server in OLO_REX_TEST_BUILDS in a private network namespace"]
fn stopping_a_reverse_listener_reports_an_unconfirmed_close_after_disconnection() -> scratch::Result {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(Box::pin(check_stops(&hub)))
}

async fn check_stops(hub: &RexHub) -> scratch::Result {
    let root = std::path::PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for build in ["1.1.0-preview.4", "1.1.0-snapshot.3930"] {
        let server = scratch::Scratch::start_with(Some(root.join(build).join("rex"))).await?.ok_or("No private server")?;
        let endpoint = RexEndpoint::Unix(server.sock.clone());
        let (other, _events) = server.connect().await?;
        for disconnect in [false, true] {
            let (control, _events) = server.connect().await?;
            let (session, _, _) = server.session(&control, "Listener stop").await?;
            control.session_attach(&session).await?;
            other.session_attach(&session).await?;
            let listen = server.dir.join(if disconnect { "interrupted" } else { "connected" });
            let target = server.dir.join("local");
            let request = Request::read(true, listen.to_str().unwrap(), target.to_str().unwrap())?;
            let handle = Box::pin(approved::open(request, control.clone(), endpoint.clone(), session.clone(), None)).await?;
            let key = BlockKey { host_key: "private".into(), session_id: session.clone(), block_id: handle.block().into() };
            hub.inner.track_listener(key.clone(), Owned { handle, instance: 1, host_id: None, error: None });
            if disconnect {
                control.close();
                tokio::time::timeout(Duration::from_secs(3), control.disconnected()).await?;
            }
            let result = hub.stop_listener(&ForwardId::Listener(key.clone()), || Ok(())).await;
            assert!(!hub.inner.listeners.lock().unwrap().contains_key(&key));
            let listed = other.session_list_blocks(&session).await?.payload;
            let remains = listed.blocks.iter().any(|block| block.block_id.as_ref() == Some(&key.block_id));
            other.session_destroy(&session).await?;
            if disconnect {
                assert!(remains, "the second connection should still see the remote listener");
                assert_eq!(result.unwrap_err(), "Rex hasn’t confirmed that the forward stopped.");
            } else {
                result?;
                assert!(!remains);
            }
            control.close();
        }
        other.close();
        eprintln!("PASS {build} acknowledged and unconfirmed listener stops");
    }
    Ok(())
}

#[test]
fn a_closed_callback_cannot_supply_the_next_link_with_a_dead_port() {
    use super::super::{ActiveForward, HostRuntime};
    use crate::forwards::Made;
    use olo_rex_client::{ControlEvent, resume_local_forward};
    use serde_json::json;

    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (control, mut requests) = hub.test_requests_at(Some(75)).await;
        let (old, _earlier) = hub.test_requests_at(Some(75)).await;
        let mut host = HostRuntime::test_connected("host", HashMap::new());
        host.control = Some(control.clone());
        hub.state.lock().unwrap().hosts.insert("host".into(), host);

        for closing_session in [false, true] {
            let endpoint = RexEndpoint::Unix(Default::default());
            let resume = resume_local_forward(control.clone(), endpoint, "book".into(), "callback".into(), "127.0.0.1".into(), 1234, 0);
            let (handle, ()) = tokio::join!(resume, async {
                let (msg, reply) = requests.recv().await.unwrap();
                assert_eq!(msg["method"], "session.own_block");
                reply.send(json!({})).unwrap();
            });
            let handle = handle.unwrap();
            let stopped = handle.stopped();
            let local_addr = handle.local_addr;
            hub.state.lock().unwrap().forwards.push(ActiveForward {
                id: "item".into(),
                host_key: "host".into(),
                remote_host: "127.0.0.1".into(),
                remote_port: 1234,
                local_addr,
                state: ForwardState::Active,
                made: Made::Link,
                kept: false,
                handle,
            });

            let closed = |session, block| {
                ControlEvent::parse(
                    "session_event",
                    json!({
                        "session_id": session, "event": {"type": "block_closed", "payload": {"block_id":block}}
                    }),
                )
            };
            let event = closed("book", "callback");
            hub.inner.lost_listener("host", &old, 1, &event);
            hub.inner.lost_listener("host", &control, 2, &closed("other", "callback"));
            hub.inner.lost_listener("host", &control, 3, &closed("book", "other"));
            assert_eq!(hub.inner.ensure_ephemeral_forward("host", "book", "127.0.0.1", 1234).await.unwrap(), local_addr.port());

            let event = if closing_session { ControlEvent::SessionDestroyed { session_id: "book".into() } } else { event };
            hub.inner.lost_listener("host", &control, 4, &event);
            assert!(hub.state.lock().unwrap().forwards.is_empty(), "the next link would reuse the stale listener");
            tokio::time::timeout(Duration::from_secs(2), stopped).await.unwrap();
            assert!(requests.try_recv().is_err(), "the closed block should not receive another close");
        }
    });
}
