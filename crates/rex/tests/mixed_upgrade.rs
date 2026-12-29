//! Keep a second server's terminal, transfer and callbacks alive while the
//! first endpoint changes build. Everything runs on private Unix sockets.
#![cfg(target_os = "linux")]

use olo_rex_client::{
    ApiRange, ControlClient, ControlEvent, DATA_TERMINAL_SUBPROTOCOL, KeyEvent, RexEndpoint, ServerStatus, TerminalDataStream, TerminalStreamFrame, manage::upgrade::verified_build, open_bytes_stream,
};
use serde_json::json;
use std::{fs, path::PathBuf, time::Duration};
use tokio::{net::UnixStream, time::timeout};

mod scratch;
use scratch::{Events, Result, Scratch};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

const OLD: &str = "1.0.1";
const NEW: &str = "1.1.0-snapshot.3930";

async fn verify(client: &ControlClient, expected: &str, selected: u32) -> Result<ServerStatus> {
    let (commit, maximum) = verified_build(expected).ok_or("unverified build")?;
    let status = client.session_bootstrap("all", None, None, &[]).await?.payload.server_status;
    let version = client.server_version().await?.payload;
    assert_eq!(version.version, expected);
    client.client_keymap(&[], &[], &[]).await?;
    assert_eq!(version.commit, commit);
    assert_eq!((version.api_revision, client.welcome.api_server_revision, client.api_revision()), (maximum, maximum, selected));
    eprintln!("Private server {expected}, maximum {maximum}, selected {selected}");
    Ok(status)
}

async fn setup_prompt(server: &Scratch, client: &ControlClient) -> Result {
    let config = server.dir.join("home/.config/rex");
    fs::create_dir_all(&config)?;
    fs::write(config.join("init.lua"), r#"rex.action{name="fixture_input",title="Input",run=function() return rex.ui.input{title="Label"} end}"#)?;
    assert_eq!(client.server_config_reload().await?.payload["diagnostics"], json!([]));
    Ok(())
}

async fn prompt(events: &mut Events) -> Result<String> {
    while let Some(message) = events.recv().await {
        if let ControlEvent::ClientPromptRequested(req) = message.event {
            assert_eq!(req.prompt.kind, "input");
            assert_eq!(req.prompt.title, "Label");
            return Ok(req.call_id);
        }
    }
    Err("the prompt stream closed".into())
}

async fn answered_here(client: &ControlClient, events: &mut Events, label: &str) -> Result {
    let (reply, sent) = tokio::join!(client.client_action("fixture_input", None, "api", None, None, None, None), async {
        let id = prompt(events).await?;
        client.client_reply_ok(&id, json!({"text":label})).await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    });
    sent?;
    assert_eq!(reply?.payload.result, Some(json!(label)));
    Ok(())
}

async fn marker(stream: &mut TerminalDataStream<UnixStream>, wanted: u8) -> Result {
    loop {
        let TerminalStreamFrame::Bytes(bytes) = stream.next_frame().await? else { return Err("the independent shell stopped".into()) };
        if bytes.contains(&wanted) {
            return Ok(());
        }
    }
}

#[tokio::test]
#[ignore = "needs verified OLO_REX_TEST_BUILDS and private unprivileged Bubblewrap"]
async fn changing_one_build_keeps_the_other_hosts_stream_transfer_and_replies() -> Result {
    timeout(Duration::from_secs(45), exercise()).await??;
    Ok(())
}

async fn exercise() -> Result {
    let builds = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?).canonicalize()?;
    let stage = test_dir::new("rex-replacement-");
    let program = stage.path().join("rex");
    let replacement = stage.path().join("next");
    fs::copy(builds.join(OLD).join("rex"), &program)?;
    fs::copy(builds.join(NEW).join("rex"), &replacement)?;
    let mut changing = Scratch::start_with(Some(program.clone())).await?.ok_or("missing first fixture")?;
    let steady = Scratch::start_with(Some(builds.join(NEW).join("rex"))).await?.ok_or("missing second fixture")?;
    let (before, mut old_events) = changing.connect_with_range(ApiRange::pinned(19)).await?;
    let (live, mut live_events) = steady.connect_with_range(ApiRange::pinned(75)).await?;
    let retired = verify(&before, OLD, 19).await?;
    let survivor = verify(&live, NEW, 75).await?;
    assert!(!before.supports("client.undo_close") && live.supports("client.undo_close"));
    let (old_session, _, old_pane) = changing.session(&before, "Retire").await?;
    before.session_attach(&old_session).await?;
    let (session, _, pane) = steady.session(&live, "Keep").await?;
    live.session_attach(&session).await?;
    setup_prompt(&changing, &before).await?;
    setup_prompt(&steady, &live).await?;

    let key = KeyEvent { key: "key_g".into(), mods: "ctrl".into(), consumed_mods: "".into(), text: "".into(), unshifted_codepoint: 103, composing: false, action: "press".into() };
    before.client_key(&old_session, Some(&old_pane), &key, None).await?;
    let pid = live.terminal_process(&session, &pane).await?.payload.child.ok_or("missing private shell")?.pid;
    let ticket = live.data_connect(&session, &pane, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket;
    let mut stream = TerminalDataStream::connect_hello(UnixStream::connect(&steady.sock).await?, "localhost", &ticket).await?;
    let TerminalStreamFrame::Bytes(snapshot) = stream.next_frame().await? else { return Err("missing terminal snapshot".into()) };
    assert!(snapshot.starts_with(b"GHOSTSNP"));
    live.terminal_write(&session, &pane, "saved=alive; printf '\\005'\n").await?;
    marker(&mut stream, 5).await?;

    let payload = vec![b'k'; 1024 * 1024];
    let file = steady.dir.join("download");
    fs::write(&file, &payload)?;
    let reference = format!("download:{}", uuid::Uuid::new_v4());
    let begun = live.terminal_download_begin(&session, &pane, &reference, file.to_str().unwrap(), None).await?;
    let ticket = begun.payload.ticket.ok_or("missing ticket")?;
    let mut bytes = open_bytes_stream(&RexEndpoint::Unix(steady.sock.clone()), &ticket).await?;
    let mut received = bytes.read_chunk_until_eof().await?.ok_or("empty download")?;
    assert!(!received.is_empty() && received.len() < payload.len());

    // The first launcher mounts its executable by path. Replace only our
    // temporary copy, then reopen the same socket and state directory.
    fs::rename(&replacement, &program)?;
    let (old_call, overlapped) = tokio::join!(before.client_action("fixture_input", None, "api", None, None, None, None), async {
        let obsolete = prompt(&mut old_events).await?;
        let (restarted, streamed) = tokio::join!(changing.replace(), async {
            live.terminal_write(&session, &pane, "test \"$saved\" = alive && printf '\\006'\n").await?;
            marker(&mut stream, 6).await?;
            while let Some(chunk) = bytes.read_chunk_until_eof().await? {
                assert!(chunk.len() <= payload.len() - received.len());
                received.extend_from_slice(&chunk);
            }
            assert_eq!(received.len(), payload.len());
            assert!(received == payload);
            Ok::<(), Box<dyn std::error::Error>>(())
        });
        restarted?;
        streamed?;
        before.disconnected().await;
        assert!(before.client_reply_ok(&obsolete, json!({"text":"retired"})).await.is_err());
        assert!(before.client_key(&old_session, Some(&old_pane), &key, None).await.is_err());
        Ok::<(), Box<dyn std::error::Error>>(())
    });
    overlapped?;
    assert!(old_call.is_err());

    let (after, mut new_events) = changing.connect_with_range(ApiRange::pinned(75)).await?;
    let active = verify(&after, NEW, 75).await?;
    assert_ne!(retired.instance_id, active.instance_id);
    assert_eq!(retired.host_id, active.host_id);
    assert!(!before.same_connection(&after));
    assert!(after.session_view(&old_session).await.is_err());
    assert_eq!(survivor.instance_id, live.server_status().await?.payload.instance_id);
    assert_eq!(live.terminal_process(&session, &pane).await?.payload.child.ok_or("surviving shell exited")?.pid, pid);
    live.client_key(&session, Some(&pane), &key, None).await?;
    assert!(after.supports("client.undo_close"));
    let (created, _, fresh) = changing.session(&after, "New").await?;
    after.session_attach(&created).await?;
    after.terminal_resize(&created, &fresh, 84, 28, Some(8), Some(16)).await?;
    after.client_key(&created, Some(&fresh), &key, None).await?;
    setup_prompt(&changing, &after).await?;
    tokio::try_join!(answered_here(&after, &mut new_events, "replaced"), answered_here(&live, &mut live_events, "steady"))?;
    stream.close_clean().await;
    after.session_destroy(&created).await?;
    live.session_destroy(&session).await?;
    Ok(())
}
