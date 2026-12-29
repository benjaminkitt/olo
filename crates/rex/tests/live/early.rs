//! Early wire contracts negotiated against each private server build.
use super::*;

#[tokio::test]
#[ignore = "needs the verified private OLO_REX_TEST_BUILDS binaries"]
async fn pinned_sessions_shortcuts_and_transfers_from_one_through_nineteen() -> Result {
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
    for (version, maximum) in PINNED_BUILDS {
        let server = Scratch::start_with(Some(root.join(version).join("rex"))).await?.ok_or("The selected server did not start")?;
        for revision in 1..=19 {
            eprintln!("Testing {version} at API {revision}");
            timeout(Duration::from_secs(12), exercise(&server, version, maximum, revision)).await??;
        }
        eprintln!("PASS {version} at API 1 through 19");
    }
    Ok(())
}

async fn exercise(server: &Scratch, version: &str, maximum: u32, revision: u32) -> Result {
    let (client, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
    assert_eq!(client.api_revision(), revision);
    assert_eq!(client.welcome.api_server_revision, maximum);
    assert_eq!(client.server_version().await?.payload.version, version);
    assert!(!client.supports("client.undo_close"));
    assert!(client.session_list().await?.payload.is_empty());
    // An upload can insert its path at the prompt. Keep the receiver a
    // literal byte sink, even if the server changes the path's spelling.
    let created = client
        .session_create(
            Some("Early API"),
            Some(json!({
                "shell":"none", "command":["/bin/cat"], "cwd":server.dir.join("home")
            })),
        )
        .await?
        .payload;
    let sid = created["session_id"].as_str().ok_or("missing session")?;
    let bid = created["initial_windows"][0]["block_ids"][0].as_str().ok_or("missing terminal")?;
    let requests = [DataTicketRequest { creator_name: "com.superlogical.terminal".into(), data_ref_id: "terminal".into(), subprotocol: Some(DATA_TERMINAL_SUBPROTOCOL.into()) }];
    let boot = client.session_bootstrap("all", Some(sid), None, &requests).await?.payload;
    let original = client.terminal_process(sid, bid).await?.payload.child.ok_or("missing terminal process")?.pid;
    let ticket = if revision < 8 {
        assert!(boot.data_tickets.as_ref().is_none_or(Vec::is_empty));
        client.data_connect(sid, bid, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket
    } else {
        let mut tickets = boot.data_tickets.ok_or("missing bootstrap tickets")?;
        assert_eq!(tickets.len(), 1);
        tickets.remove(0).ticket
    };
    let endpoint = RexEndpoint::Unix(server.sock.clone());
    let (transport, host) = endpoint.connect_stream().await?;
    let mut terminal = TerminalDataStream::connect_hello(transport, &host, &ticket).await?;
    let mut prefix = Vec::new();
    while prefix.len() < 8 {
        let TerminalStreamFrame::Bytes(chunk) = terminal.next_frame().await? else { return Err("missing snapshot".into()) };
        prefix.extend(chunk.iter().take(8 - prefix.len()).copied());
    }
    assert_eq!(prefix.as_slice(), b"GHOSTSNP");
    client.terminal_resize(sid, bid, 81, 25, Some(7), Some(15)).await?;
    let modes = client.terminal_modes(sid, bid).await;
    if revision < 3 {
        assert!(matches!(modes, Err(RexError::UnsupportedRevision { required: 3, .. })));
    } else {
        modes?;
    }
    let action = KeymapAction { name: "fixture.shortcut".into(), kind: Some("client".into()), ..Default::default() };
    let binding = KeymapBinding { keys: vec!["ctrl+g".into()], action: action.name.clone(), ..Default::default() };
    let layer = KeymapLayer { name: "Default".into(), bindings: vec![binding], ..Default::default() };
    let keys = client.client_keymap(&[action], &[layer], &[]).await?.payload;
    assert!(keys.bindings.iter().any(|b| b.keys == ["ctrl+g"] && b.action == "fixture.shortcut"));

    let data = b"abc\x00\x7f\xff\r\n";
    let reference = format!("upload:{}", Uuid::new_v4());
    let upload = client.terminal_upload_begin(sid, bid, &reference, "raw.bin", data.len() as u64, None).await;
    if revision < 11 {
        assert!(matches!(upload, Err(RexError::UnsupportedRevision { required: 11, .. })));
    } else {
        let mut stream = open_bytes_stream(&endpoint, &upload?.payload.ticket).await?;
        stream.write_all(data).await?;
        stream.finish_write().await?;
        stream.finish_transfer().await?;
    }
    let source = server.dir.join("fixture.bin");
    fs::write(&source, data)?;
    let reference = format!("download:{}", Uuid::new_v4());
    let download = client.terminal_download_begin(sid, bid, &reference, source.to_str().unwrap(), None).await;
    if revision < 13 {
        assert!(matches!(download, Err(RexError::UnsupportedRevision { required: 13, .. })));
    } else {
        let ticket = download?.payload.ticket.ok_or("missing download ticket")?;
        let mut stream = open_bytes_stream(&endpoint, &ticket).await?;
        let mut received = Vec::new();
        while let Some(chunk) = stream.read_chunk_until_eof().await? {
            assert!(received.len() + chunk.len() <= data.len());
            received.extend_from_slice(&chunk);
        }
        stream.finish_transfer().await?;
        assert_eq!(received.as_slice(), data);
    }

    terminal.close_clean().await;
    client.close();
    client.disconnected().await;
    let (next, _events) = server.connect_with_range(ApiRange::pinned(revision)).await?;
    assert_eq!(next.server_status().await?.payload.instance_id, boot.server_status.instance_id);
    let view = next.session_attach(sid).await?.payload.view;
    assert!(view.find_block(bid).is_some());
    assert_eq!(next.terminal_process(sid, bid).await?.payload.child.ok_or("lost terminal process")?.pid, original);
    next.session_destroy(sid).await?;
    next.close();
    Ok(())
}
