//! A private Rex process and its client share only these scratch paths.
//! No listener uses a host network or the person's SSH agent.
use olo_rex_client::{
    ControlClient, ControlEvent, RexEndpoint,
    tunnel::approved::{self, Handle, Lifetime, Request},
};
use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};

mod scratch;
use scratch::{Events, Result, Scratch};

async fn round_trip(listener: &Path, target: &UnixListener, control: &ControlClient, events: &mut Events, handle: &Handle) -> Result {
    let mut input = UnixStream::connect(listener).await?;
    if handle.request().reverse() {
        loop {
            let received = events.recv().await.ok_or("lost the owner connection")?;
            let ControlEvent::BlockEvent { block_id, creator_name, name, payload, .. } = received.event else { continue };
            if block_id != handle.block() || name != "connection_requested" {
                continue;
            }
            assert_eq!(creator_name, "com.superlogical.tunnel");
            let client = payload["client"].as_str().ok_or("missing owner")?;
            let reference = payload["ref"].as_str().ok_or("missing data ref")?;
            assert!(!handle.incoming(control, "some-other-client", reference));
            assert!(handle.incoming(control, client, reference));
            break;
        }
    }
    input.write_all(b"request").await?;
    input.shutdown().await?;
    let mut accepted = target.accept().await?.0;
    let mut bytes = Vec::new();
    accepted.read_to_end(&mut bytes).await?;
    assert_eq!(bytes, b"request");
    accepted.write_all(b"answer").await?;
    accepted.shutdown().await?;
    bytes.clear();
    input.read_to_end(&mut bytes).await?;
    assert_eq!(bytes, b"answer");
    Ok(())
}

#[tokio::test]
async fn timed_forwards_close_active_connections_only_at_a_fixed_cutoff() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    let endpoint = RexEndpoint::Unix(server.sock.clone());
    let (control, _events) = server.connect().await?;
    let (session, _, _) = server.session(&control, "Timed forward fixture").await?;
    control.session_attach(&session).await?;
    // The client and server share the scratch directory. Each forward
    // has its own socket so either peer can accept first.
    let check = async |name: &str, limit: Lifetime| -> Result {
        let target = server.dir.join(name);
        let destination = UnixListener::bind(&target)?;
        let request = Request::read(false, "0", target.to_str().unwrap())?.with_lifetime(limit)?;
        let handle = approved::open(request, control.clone(), endpoint.clone(), session.clone(), None).await?;
        let listener = handle.request().bind().label();
        let mut input = tokio::net::TcpStream::connect(&listener).await?;
        input.write_all(b"a").await?;
        let mut peer = timeout(Duration::from_secs(3), destination.accept()).await??.0;
        let mut data = [0u8; 1];
        timeout(Duration::from_secs(3), peer.read_exact(&mut data)).await??;
        assert_eq!(&data, b"a");
        assert!(handle.save().is_some());
        if matches!(limit, Lifetime::Idle(_)) {
            assert!(timeout(Duration::from_millis(1250), handle.stopped()).await.is_err());
            input.write_all(b"b").await?;
            timeout(Duration::from_secs(3), peer.read_exact(&mut data)).await??;
            assert_eq!(&data, b"b");
            input.shutdown().await?;
            peer.shutdown().await?;
        }
        timeout(Duration::from_secs(6), handle.stopped()).await?;
        assert_eq!(handle.expiry_confirmed(), Some(true));
        assert_eq!(handle.active(), 0);
        assert!(handle.save().is_none());
        assert!(tokio::net::TcpStream::connect(&listener).await.is_err());
        let blocks = control.session_list_blocks(&session).await?.payload;
        assert!(!blocks.blocks.iter().any(|b| b.block_id.as_deref() == Some(handle.block())));
        Ok(())
    };
    tokio::try_join!(check("fixed-peer", Lifetime::After(3)), check("idle-peer", Lifetime::Idle(1)))?;
    control.session_destroy(&session).await?;
    Ok(())
}

#[tokio::test]
async fn a_retired_session_or_transferred_block_ends_the_suspended_listener() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    std::fs::set_permissions(&server.dir, std::fs::Permissions::from_mode(0o700))?;
    let endpoint = RexEndpoint::Unix(server.sock.clone());
    for (retired, limit) in [(true, Lifetime::After(60)), (false, Lifetime::Idle(60))] {
        let (before, _events) = server.connect().await?;
        let (session, _, _) = server.session(&before, "Listener lifetime").await?;
        before.session_attach(&session).await?;
        let (other, _events) = server.connect().await?;
        other.session_attach(&session).await?;
        let listener = server.dir.join("temporary");
        let target = server.dir.join("destination");
        let request = Request::read(false, listener.to_str().unwrap(), target.to_str().unwrap())?.with_lifetime(limit)?;
        let handle = approved::open(request, before.clone(), endpoint.clone(), session.clone(), None).await?;
        let saved = handle.save().ok_or("Missing listener handoff")?;
        assert!(listener.exists());
        before.close();
        timeout(Duration::from_secs(3), before.disconnected()).await?;

        // A transport failure alone cannot establish that the session ended.
        assert!(handle.resume(before.clone(), endpoint.clone()).await.is_err());
        assert!(listener.exists() && handle.save().is_some());
        if retired {
            other.session_destroy(&session).await?;
        } else {
            other.session_claim_blocks(&session, &[handle.block().to_owned()], true).await?;
            let blocks = other.session_list_blocks(&session).await?.payload.blocks;
            assert!(blocks.iter().any(|b| b.block_id.as_deref() == Some(handle.block()) && b.owner.as_deref() == other.client_id()));
        }
        let (next, _events) = server.connect().await?;
        next.session_bootstrap("all", None, None, &[]).await?;
        let failure = handle.resume(next.clone(), endpoint.clone()).await.unwrap_err();
        if let olo_rex_client::RexError::Api(api) = &failure {
            eprintln!("Resume after session retirement returned {} ({})", api.code, api.status);
        }
        timeout(Duration::from_secs(2), handle.stopped()).await.map_err(|_| "The retired listener stayed bound after reconnect")?;
        assert!(!listener.exists() && handle.save().is_none());
        assert_eq!(handle.expiry_confirmed(), None);
        assert!(saved.restore(next.clone(), endpoint.clone(), None).await.is_err());
        assert!(!listener.exists());
        if !retired {
            // Retiring the old listener must leave the new owner's block intact.
            let blocks = other.session_list_blocks(&session).await?.payload.blocks;
            assert!(blocks.iter().any(|b| b.block_id.as_deref() == Some(handle.block()) && b.owner.as_deref() == other.client_id()));
            other.tunnel_info(&session, handle.block()).await?;
            other.session_destroy(&session).await?;
        }
        next.close();
        other.close();
    }
    Ok(())
}

#[tokio::test]
async fn unix_forwards_connect_only_the_owner_and_resume_after_interruption() -> Result {
    let Some(server) = Scratch::start().await? else { return Ok(()) };
    std::fs::set_permissions(&server.dir, std::fs::Permissions::from_mode(0o700))?;
    let endpoint = RexEndpoint::Unix(server.sock.clone());
    let (mut control, mut events) = server.connect().await?;
    let (session, _, _) = server.session(&control, "Forward fixture").await?;
    control.session_attach(&session).await?;
    for reverse in [false, true] {
        let listener = server.dir.join(if reverse { "reverse" } else { "dial" });
        let target = server.dir.join(if reverse { "local" } else { "peer" });
        let request = Request::read(reverse, listener.to_str().unwrap(), target.to_str().unwrap())?;
        let socket = UnixListener::bind(&target)?;
        let cancelled = approved::open_if(request.clone(), control.clone(), endpoint.clone(), session.clone(), None, || Err("cancelled".to_owned())).await;
        assert!(cancelled.is_err() && !listener.exists());
        let opened = approved::open(request, control.clone(), endpoint.clone(), session.clone(), None).await;
        if control.api_revision() < 28 {
            assert!(opened.is_err() && !listener.exists());
            continue;
        }
        let handle = opened?;
        timeout(Duration::from_secs(6), round_trip(&listener, &socket, &control, &mut events, &handle)).await??;

        let previous = control;
        previous.close();
        timeout(Duration::from_secs(3), previous.disconnected()).await?;
        (control, events) = server.connect().await?;
        control.session_bootstrap("all", None, None, &[]).await?;
        handle.resume(control.clone(), endpoint.clone()).await?;
        assert!(!handle.connected(&previous));
        timeout(Duration::from_secs(6), round_trip(&listener, &socket, &control, &mut events, &handle)).await??;
        let saved = serde_json::to_value(handle.save().unwrap())?;
        let fields = saved.as_object().unwrap();
        assert!(fields.keys().all(|key| matches!(key.as_str(), "session" | "block" | "owner" | "reverse" | "bind" | "target" | "socket")));
        let record: approved::Saved = serde_json::from_value(saved)?;
        let other = RexEndpoint::parse_login("https://other@127.0.0.1", Default::default(), None)?;
        assert!(matches!(record.restore(control.clone(), other, None).await, Err(olo_rex_client::RexError::InvalidEndpoint(_))));
        if !reverse {
            assert!(record.restore(control.clone(), endpoint.clone(), None).await.is_err());
            assert!(listener.exists());
        }
        let stopped = handle.stopped();
        assert!(handle.release(&control, 0));
        timeout(Duration::from_secs(3), stopped).await?;
        control.close();
        timeout(Duration::from_secs(3), control.disconnected()).await?;
        (control, events) = server.connect().await?;
        control.session_bootstrap("all", None, None, &[]).await?;
        control.session_attach(&session).await?;
        let handle = record.restore(control.clone(), endpoint.clone(), None).await?;
        timeout(Duration::from_secs(6), round_trip(&listener, &socket, &control, &mut events, &handle)).await??;

        let stopped = handle.stopped();
        if reverse {
            let (other, _) = server.connect().await?;
            other.session_bootstrap("all", None, None, &[]).await?;
            control.session_disown_block(&session, handle.block()).await?;
            other.session_own_block(&session, handle.block()).await?;
            // The other client's RPC watermark cannot order events on the
            // original connection. Follow the ownership event the hub sees.
            let owner = other.client_id().ok_or("missing new client ID")?;
            let revoked = timeout(Duration::from_secs(3), async {
                loop {
                    let event = events.recv().await.ok_or("the original client disconnected")?;
                    if let ControlEvent::BlockOwnerChanged { session_id, block_id, owner: Some(next) } = event.event
                        && session_id == session
                        && block_id == handle.block()
                        && next == owner
                    {
                        break Ok::<_, &'static str>(event.seq);
                    }
                }
            })
            .await??;
            assert_ne!(revoked, 0);
            assert!(!handle.release(&previous, revoked));
            assert!(!handle.release(&other, revoked));
            assert!(handle.release(&control, revoked));
            timeout(Duration::from_secs(3), stopped).await?;
            // The original listener must not close the other client's block.
            other.tunnel_info(&session, handle.block()).await?;
            other.block_close(&session, handle.block()).await?;
        } else {
            drop(handle);
            timeout(Duration::from_secs(3), stopped).await?;
        }
        timeout(Duration::from_secs(3), async {
            while listener.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
    }
    control.session_destroy(&session).await?;
    Ok(())
}
