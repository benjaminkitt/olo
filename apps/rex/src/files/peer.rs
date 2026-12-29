//! Exercise the app's transfer path with a private server and cache.
//! The test client treats the peer as remote, over its own Unix socket.
use super::*;
use std::{fs, task::Poll};
use tokio::time::{sleep, timeout};

#[path = "../../../../crates/rex/tests/scratch/mod.rs"]
mod scratch;

#[path = "relay_test.rs"]
mod relay;

#[path = "upload_test.rs"]
mod interrupted;

fn private_files(binary: &Path, test: &str) -> Option<String> {
    let mut parent = None;
    olo_kit::lint::own_program_with(test, |cmd| {
        let home = parent.insert(crate::test_dir::with_limit("rex-files-", 60));
        cmd.env_clear().env("PATH", "/usr/bin:/bin").env("OLO_REX_TEST_BIN", binary);
        for name in ["LD_LIBRARY_PATH", "RUST_MIN_STACK", "OLO_REX_TEST_REVISION"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        for name in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "OLO_REX_TEST_DIR"] {
            cmd.env(name, home.path());
        }
        cmd.env("REX_SERVER_SOCKET", home.path().join("unused.sock")).env("OLO_REX_TRANSFER_PAUSE_MS", "5");
    })
}

#[test]
fn terminal_and_preview_streams_follow_the_selected_local_socket() -> scratch::Result {
    const NAME: &str = "hub::files::preview::peer::terminal_and_preview_streams_follow_the_selected_local_socket";
    let Some(binary) = std::env::var_os("OLO_REX_TEST_BIN").map(PathBuf::from) else {
        eprintln!("Set OLO_REX_TEST_BIN to a private Rex executable to check local streams.");
        return Ok(());
    };
    let binary = binary.canonicalize()?;
    if binary.starts_with("/usr") || binary.starts_with("/opt") {
        eprintln!("Use a separate private executable for the local stream check.");
        return Ok(());
    }
    if let Some(log) = private_files(&binary, NAME) {
        assert!(log.contains("Verified the local terminal and preview on one private socket"));
        println!("Verified the local terminal and preview on one private socket");
        return Ok(());
    }
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_DIR").unwrap());
    assert_eq!(root, root.canonicalize()?);
    assert!(root.file_name().unwrap().to_string_lossy().starts_with("rex-files-"));
    assert_eq!(olo_xdg::cache_dir(), root.join("olo"));
    let other = root.join("unused.sock");
    assert_eq!(olo_rex_client::local_socket_candidates(), [other.clone()]);
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let listener = tokio::net::UnixListener::bind(&other)?;
        let work = Box::pin(selected_streams(&hub, &root, binary));
        tokio::select! {
            biased;
            _ = listener.accept() => panic!("a stream contacted a different local listener"),
            answer = timeout(Duration::from_secs(20), work) => answer??,
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    println!("Verified the local terminal and preview on one private socket");
    Ok(())
}

async fn selected_streams(hub: &RexHub, root: &Path, binary: PathBuf) -> scratch::Result {
    let server = scratch::Scratch::start_with(Some(binary)).await?.ok_or("No private server")?;
    assert_eq!(server.dir.parent(), Some(root));
    let (ctrl, _events) = server.connect().await?;
    let (sid, _, bid) = server.session(&ctrl, "Selected socket").await?;
    ctrl.session_bootstrap("all", Some(&sid), None, &[]).await?;
    ctrl.block_creator_list().await?;
    ctrl.session_own_block(&sid, &bid).await?;
    ctrl.terminal_resize(&sid, &bid, 80, 24, None, None).await?;
    let key = BlockKey { host_key: "local".into(), session_id: sid.clone(), block_id: bid };
    let view = ctrl.session_view(&sid).await?.payload;
    let mut host = HostRuntime::test_connected("local", HashMap::from([(sid.clone(), view)]));
    host.is_local = true;
    host.control = Some(ctrl.clone());
    host.server_status = Some(ctrl.server_status().await?.payload);
    host.endpoint = Some(RexEndpoint::Local { autostart: true });
    host.server_socket = Some(server.sock.clone());
    {
        let mut state = hub.state.lock().unwrap();
        let block = BlockRuntime::new(80, 24, &state.active_theme());
        state.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        state.hosts.insert(key.host_key.clone(), host);
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    hub.with_control("local", move |client, endpoint, _| async move {
        let _ = send.send((client, endpoint));
    })
    .ok_or("No stream endpoint")?;
    let (client, endpoint) = receive.await?;
    assert!(ctrl.same_connection(&client));
    let ticket = terminal_ticket(&client, &key).await?;
    let mut terminal = open_terminal_stream(&endpoint).await?.hello(&ticket).await?;
    let TerminalStreamFrame::Bytes(snapshot) = terminal.next_frame().await? else { return Err("Missing terminal snapshot".into()) };
    assert!(snapshot.starts_with(b"GHOSTSNP"));

    // Force a fresh transfer through the preview reader. Opening a local
    // path through the UI could use the same filesystem without a stream.
    let file = server.dir.join("home/selected.bin");
    let expected: Vec<_> = (0..=255u8).cycle().take(131_073).collect();
    fs::write(&file, &expected)?;
    let pane = hub.file_pane(&key)?;
    let preview = Box::pin(pane.transfer(pane.download(file.to_str().unwrap()))).await?;
    assert_ne!(preview, file);
    assert_eq!(fs::read(&preview)?, expected);
    assert!(matches!(hub.state.lock().unwrap().hosts["local"].endpoint, Some(RexEndpoint::Local { autostart: true })));
    ctrl.session_destroy(&sid).await?;
    Ok(())
}

#[test]
fn an_ordered_upload_and_a_cancelled_download_on_a_private_peer() -> scratch::Result {
    let Some(binary) = std::env::var_os("OLO_REX_TEST_BIN").map(PathBuf::from) else {
        eprintln!("Set OLO_REX_TEST_BIN to a trusted Rex binary to check file transfers.");
        return Ok(());
    };
    assert!(binary.is_absolute() && binary.is_file());
    let test = "hub::files::preview::peer::an_ordered_upload_and_a_cancelled_download_on_a_private_peer";
    if let Some(log) = private_files(&binary, test) {
        assert!(log.contains("Checked the private file transfers"));
        assert!(log.contains("Stopped the second preview with no partial batch"));
        println!("Stopped the second preview with no partial batch");
        if let Ok(requested) = std::env::var("OLO_REX_TEST_REVISION") {
            let revision = requested.parse::<u32>()?;
            assert!(log.contains(&format!("Checked the folder transfer boundary at API {revision}.")));
            println!("Checked the folder transfer boundary at API {revision}.");
        }
        if log.contains("Checked Quick Look at capacity") {
            println!("Checked Quick Look at capacity on a versioned private peer.");
        }
        if log.contains("Checked interrupted data streams and a fresh drop") {
            println!("Checked interrupted data streams and a fresh drop between private Rex browsers");
        }
        if log.contains("Verified viewer content from another private browser") {
            println!("Verified viewer content from another private browser");
        }
        if log.contains("Interrupted second uploads before insertion") {
            println!("Interrupted second uploads before insertion with Stop and connection loss");
        }
        if log.contains("Verified browser drag bytes") {
            println!("Verified browser drag bytes with the private server");
        }
        return Ok(());
    }
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_DIR").unwrap());
    assert_eq!(root, root.canonicalize()?);
    assert!(root.file_name().unwrap().to_string_lossy().starts_with("rex-files-"));
    assert_eq!(olo_xdg::cache_dir(), root.join("olo"));
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async { timeout(Duration::from_secs(35), Box::pin(transfers(&hub, &root, binary))).await })??;
    println!("Checked the private file transfers");
    Ok(())
}

async fn stop_second_preview(hub: &RexHub, pane: &Pane, second: &Path, cache: &Path) -> scratch::Result {
    let first = second.with_file_name("Early.txt");
    fs::write(&first, b"First")?;
    let paths = [first.to_str().unwrap().to_owned(), second.to_str().unwrap().to_owned()];
    let mut pending = Box::pin(pane.transfer(pane.prepare_files(&paths)));
    let id = std::future::poll_fn(|cx| {
        match pending.as_mut().poll(cx) {
            Poll::Ready(Err(e)) => panic!("the preview failed before Stop: {e}"),
            Poll::Ready(Ok(_)) => panic!("the second download finished before Stop"),
            Poll::Pending => {}
        }
        let block = pane.block.lock().unwrap();
        let Some(progress) = &block.upload_progress else { return Poll::Pending };
        if progress.said.contains("For preview.bin") { Poll::Ready(progress.id) } else { Poll::Pending }
    })
    .await;
    assert_eq!(cache.read_dir()?.count(), 2);
    assert!(hub.state.lock().unwrap().quick_look_cache.is_empty());
    hub.stop_transfer(&pane.key, id);
    assert_eq!(pending.await.err().as_deref(), Some("Transfer cancelled."));
    assert!(pane.job_id().is_none() && pane.block.lock().unwrap().upload_progress.is_none());
    while cache.read_dir()?.next().is_some() {
        sleep(Duration::from_millis(10)).await;
    }
    assert!(hub.state.lock().unwrap().quick_look_cache.is_empty());
    assert_eq!(fs::read(&first)?, b"First");
    println!("Stopped the second preview with no partial batch");
    Ok(())
}

async fn transfers(hub: &RexHub, root: &Path, binary: PathBuf) -> scratch::Result {
    let server = scratch::Scratch::start_with(Some(binary)).await?.unwrap();
    assert_eq!(server.dir.parent(), Some(root));
    let (ctrl, _events) = server.connect().await?;
    let (sid, _, bid) = server.session(&ctrl, "Transfers").await?;
    ctrl.session_bootstrap("all", Some(&sid), None, &[]).await?;
    let status = ctrl.server_status().await?.payload;
    ctrl.block_creator_list().await?;
    ctrl.terminal_resize(&sid, &bid, 420, 24, None, None).await?;
    let process = loop {
        let p = ctrl.terminal_process(&sid, &bid).await?.payload;
        if matches!((&p.child, &p.foreground), (Some(child), Some(shell)) if child.pid == shell.pid && shell.name == "bash")
            && !ctrl.terminal_format(&sid, &bid, "text").await?.payload.trim().is_empty()
        {
            break p;
        }
        sleep(Duration::from_millis(20)).await;
    };
    let folder = ctrl.terminal_list_dir(&sid, &bid, "", None, false).await?.payload.path;
    assert_eq!(Path::new(&folder), server.dir.join("home"));
    let key = BlockKey { host_key: "peer".into(), session_id: sid.clone(), block_id: bid.clone() };
    let view = ctrl.session_view(&sid).await?.payload;
    let mut host = HostRuntime::test_connected("peer", HashMap::from([(sid.clone(), view)]));
    host.control = Some(ctrl.clone());
    host.server_status = Some(status);
    host.endpoint = Some(RexEndpoint::Unix(server.sock.clone()));
    {
        let mut state = hub.state.lock().unwrap();
        let mut block = BlockRuntime::new(420, 24, &state.active_theme());
        block.pwd.clone_from(&folder);
        block.process = Some(process);
        block.input_ready = true;
        state.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        state.hosts.insert(key.host_key.clone(), host);
    }
    let pane = hub.file_pane(&key)?;
    assert!(!pane.local && pane.is_terminal());

    // Neither input file is mounted in the server's namespace.
    let a = root.join("first.txt");
    let b = root.join("second.bin");
    let payload: Vec<_> = (0..131_073).map(|i| (i % 251) as u8).collect();
    fs::write(&a, b"First note\n")?;
    assert!(Box::pin(pane.insert_files(vec![a.clone(), b.clone()])).await.is_err());
    assert!(uploaded(&server.dir, "first.txt")?.is_none());
    assert!(!ctrl.terminal_format(&sid, &bid, "text").await?.payload.contains("first.txt"));

    Box::pin(interrupted::exercise(hub, &pane, root)).await?;
    fs::write(&b, &payload)?;
    // The shell on the private peer records the actual insertion. The
    // desktop sees a new chooser while the transfer is in flight.
    let mut upload = Box::pin(pane.insert_files(vec![a.clone(), b.clone()]));
    std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = upload.as_mut().poll(cx) {
            panic!("the upload ended before its first progress update: {result:?}");
        }
        if pane.block.lock().unwrap().upload_progress.is_some() { Poll::Ready(()) } else { Poll::Pending }
    })
    .await;
    let process = {
        let mut g = pane.block.lock().unwrap();
        g.terminal.vt_write("Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n".as_bytes());
        g.process.take()
    };
    hub.set_help(&key, |h| h.auto_approve = true);
    assert!(pane.block.lock().unwrap().watch.counting(Instant::now()).is_some());
    upload.await?;
    assert!(hub.help(&key).theirs.is_some(), "the paths reached a new question without stopping Auto Approve");
    hub.set_help(&key, |h| h.auto_approve = false);
    pane.block.lock().unwrap().process = process;
    for source in [a, b] {
        let saved = uploaded(&server.dir, source.file_name().unwrap().to_str().unwrap())?.ok_or("Missing uploaded file")?;
        assert_eq!(fs::read(saved)?, fs::read(source)?);
    }
    loop {
        let screen = ctrl.terminal_format(&sid, &bid, "text").await?.payload;
        if let (Some(first), Some(second)) = (screen.find("first.txt"), screen.find("second.bin")) {
            assert!(first < second);
            assert!(!screen.contains("unfinished-"), "the retry inserted part of an earlier batch");
            assert_eq!((screen.matches("first.txt").count(), screen.matches("second.bin").count()), (1, 1));
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(pane.block.lock().unwrap().upload_progress.is_none());
    let remote = server.dir.join("home/For preview.bin");
    fs::write(&remote, &payload)?;
    let path = remote.to_str().unwrap();
    let cache = olo_xdg::cache_dir().join("rex-quicklook");
    let mut download = Box::pin(pane.transfer(pane.download(path)));
    let id = std::future::poll_fn(|cx| {
        assert!(download.as_mut().poll(cx).is_pending(), "the first download ended before Stop");
        pane.block.lock().unwrap().upload_progress.as_ref().map_or(Poll::Pending, |progress| Poll::Ready(progress.id))
    })
    .await;
    hub.stop_transfer(&key, id);
    assert_eq!(download.await.unwrap_err(), "Transfer cancelled.");
    assert!(pane.block.lock().unwrap().upload_progress.is_none());
    assert!(hub.state.lock().unwrap().quick_look_cache.is_empty());
    while cache.read_dir()?.next().is_some() {
        sleep(Duration::from_millis(10)).await;
    }

    Box::pin(stop_second_preview(hub, &pane, &remote, &cache)).await?;
    let downloaded = pane.transfer(pane.download(path)).await?;
    assert!(downloaded.starts_with(&cache));
    assert_eq!(downloaded.file_name(), remote.file_name());
    assert_eq!(downloaded.symlink_metadata()?.mode() & 0o077, 0);
    assert_eq!(fs::read(&downloaded)?, payload);
    // Fill the index without opening a viewer or downloading 255 extra files.
    // Earlier servers can return bytes without a reusable version.
    let original = pane.cache_key(path);
    let extra = {
        let mut state = hub.state.lock().unwrap();
        let index = &mut state.quick_look_cache;
        index.get(&original).cloned().map(|record| {
            assert_eq!(index.len(), 1);
            for n in 1..RECORDS {
                let key = CacheKey { path: format!("/other/{n}"), ..original.clone() };
                index.insert(key, CacheEntry { used: record.used - Duration::from_secs(n as u64), ..record.clone() });
            }
            assert_eq!(index.len(), RECORDS);
            CacheKey { path: format!("/other/{}", RECORDS - 1), ..original.clone() }
        })
    };
    // A locally edited preview must survive opening the same remote name again.
    let old = SystemTime::now() - KEEP - Duration::from_secs(60);
    let expired = crate::files_sock::create_private_stage_dir(&cache, "view-")?;
    let unused = expired.join("Unused");
    fs::write(&unused, b"Old preview")?;
    fs::File::open(&unused)?.set_modified(old)?;
    fs::File::open(&expired)?.set_modified(old)?;
    fs::File::open(downloaded.parent().unwrap())?.set_modified(old)?;
    // Editing the same inode refreshes the file but leaves its folder old.
    fs::write(&downloaded, b"Edited locally")?;
    let next = pane.transfer(pane.download(path)).await?;
    assert_ne!(next, downloaded);
    assert!(!expired.try_exists()?, "the unused preview should expire");
    assert!(downloaded.try_exists()?, "a recent local edit disappeared");
    assert_eq!(fs::read(downloaded)?, b"Edited locally");
    assert_eq!(fs::read(&next)?, payload);
    if let Some(oldest) = extra {
        {
            let state = hub.state.lock().unwrap();
            let index = &state.quick_look_cache;
            assert_eq!(index[&original].local, next);
            assert_eq!(index.len(), RECORDS, "refreshing an existing preview evicted an unrelated file");
            assert!(index.contains_key(&oldest));
        }
        let other = server.dir.join("home/Later.bin");
        fs::write(&other, b"Later")?;
        let other = other.to_str().unwrap();
        let file = Box::pin(pane.transfer(pane.download(other))).await?;
        assert_eq!(fs::read(&file)?, b"Later");
        let other = pane.cache_key(other);
        let state = hub.state.lock().unwrap();
        let index = &state.quick_look_cache;
        assert_eq!(index[&other].local, file);
        assert_eq!(index[&original].local, next);
        assert_eq!(index.len(), RECORDS);
        assert!(!index.contains_key(&oldest));
        println!("Checked Quick Look at capacity.");
    }
    assert!(pane.block.lock().unwrap().upload_progress.is_none());
    pane.input_program().await?;
    let revision = ctrl.api_revision();
    if revision >= 23 {
        Box::pin(folder_round_trip(&pane, &folder, root)).await?;
    } else {
        assert!(!pane.can_copy_tree(true) && !pane.can_copy_tree(false));
        let empty = root.join("No folder transfer");
        let peer = Path::new(&folder).join("No folder download");
        fs::create_dir(&empty)?;
        fs::create_dir(&peer)?;
        assert!(Box::pin(pane.upload_tree(empty.clone(), folder.clone())).await.is_err());
        assert!(Box::pin(pane.download_tree(peer.to_str().unwrap().to_owned(), true, empty.clone())).await.is_err());
        assert!(empty.read_dir()?.next().is_none());
        assert!(!Path::new(&folder).join("No folder transfer").exists());
        assert!(pane.job_id().is_none());
        let request = olo_rex_client::CreateBlock { flavor: "com.superlogical.fs.fs", ..Default::default() };
        let created = ctrl.session_create_block(&sid, request).await;
        assert!(matches!(created, Err(olo_rex_client::RexError::UnsupportedRevision { required: 23, selected, .. }) if selected == revision));
    }
    println!("Checked the folder transfer boundary at API {revision}.");
    if ctrl.api_revision() >= 51 && ctrl.supports("com.superlogical.fs.drag") {
        Box::pin(browser_copy(hub, &pane, &folder, root)).await?;
    }
    ctrl.session_destroy(&sid).await?;
    Ok(())
}

async fn browser_copy(hub: &RexHub, terminal: &Pane, folder: &str, root: &Path) -> scratch::Result {
    use olo_kit_base::promise;
    let source = Path::new(folder).join("Browser");
    fs::create_dir(&source)?;
    let bytes = vec![0x5a; 131_073];
    let name = "May notes.txt";
    fs::write(source.join(name), &bytes)?;
    let written = std::time::UNIX_EPOCH + Duration::from_secs(1_710_000_000);
    fs::File::open(source.join(name))?.set_modified(written)?;
    let (pane, at, stream) = Box::pin(browser(hub, terminal, &source, name)).await?;
    let drag = pane.begin_drag(at).await?;
    let (send, receive) = oneshot::channel();
    assert!(send.send(Ok(drag)).is_ok());

    let (accepted, mut claims) = tokio::sync::mpsc::unbounded_channel();
    let promised = pane.promise_drag(move |to| accepted.send(to).unwrap()).ok_or("Missing file promise")?.offer;
    let offer = promise::Offer::read(&serde_json::to_vec(&promised)?).unwrap();
    assert!(offer.items.is_empty() && offer.socket.starts_with(root));
    let destination = root.join("Dropped");
    fs::create_dir(&destination)?;
    let dir = destination.clone();
    tokio::task::spawn_blocking(move || promise::claim(&offer, &dir)).await?.map_err(|e| format!("Tracker claim failed: {e:?}"))?;
    let folder = claims.recv().await.ok_or("No destination arrived")?;
    assert_eq!(folder.path, destination);
    assert!(destination.read_dir()?.next().is_none());
    pane.keep_drag(receive, folder, Instant::now() + Duration::from_secs(600)).await?;
    assert_eq!(fs::read(destination.join(name))?, bytes);
    assert_eq!(fs::read(source.join(name))?, bytes);
    assert_eq!(fs::metadata(destination.join(name))?.modified()?, written);
    assert!(pane.job_id().is_none() && pane.block.lock().unwrap().upload_progress.is_none());
    println!("Verified browser drag bytes");
    if pane.ctrl.supports("com.superlogical.fs.drop") {
        Box::pin(relay::exercise(hub, root, &pane, at, &source.join(name), &bytes)).await?;
    }
    stream.close_clean().await;
    Ok(())
}

async fn browser(hub: &RexHub, terminal: &Pane, source: &Path, name: &str) -> scratch::Result<(Pane, (u16, u16), TerminalDataStream<olo_rex_client::RexStream>)> {
    let ctrl = &terminal.ctrl;
    let sid = &terminal.key.session_id;
    let layout = json!({"block":{"flavor":"com.superlogical.fs.browser","options":{"working_dir":source}}});
    let created = ctrl.call_raw("session.new_window", Some(json!({"session_id":sid,"layout":layout,"focus":true}))).await?;
    let bid = created.payload["block_ids"][0].as_str().ok_or("No browser in the window")?;
    let (pane, mut grid) = Box::pin(provider_grid(hub, terminal, bid, "com.superlogical.fs")).await?;
    assert!(!pane.local && pane.offers_files());
    let at = grid.find(&pane, name).await?;
    Ok((pane, at, grid.stream))
}

struct ProviderGrid {
    stream: TerminalDataStream<olo_rex_client::RexStream>,
    attachment: Option<crate::attach::Attachment>,
    apc: InlineApcDemuxer,
}

// A terminal presentation can belong to a browser or viewer. Read its
// grid without invoking the shell provider's resize or format methods.
async fn provider_grid(hub: &RexHub, terminal: &Pane, bid: &str, creator: &str) -> scratch::Result<(Pane, ProviderGrid)> {
    let ctrl = &terminal.ctrl;
    let sid = &terminal.key.session_id;
    ctrl.session_own_block(sid, bid).await?;
    let view = ctrl.session_view(sid).await?.payload;
    let key = BlockKey { block_id: bid.into(), ..terminal.key.clone() };
    {
        let mut st = hub.state.lock().unwrap();
        let mut block = BlockRuntime::new(80, 24, &st.active_theme());
        block.creator_name = creator.into();
        st.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        st.hosts.get_mut(&key.host_key).unwrap().sessions.insert(sid.clone(), view);
    }
    let pane = hub.file_pane(&key)?;
    assert_eq!(pane.info.creator_name, creator);
    let ticket = terminal_ticket(ctrl, &key).await?;
    let stream = open_terminal_stream(&pane.endpoint).await?.hello(&ticket).await?;
    let apc = InlineApcDemuxer::new(stream.welcome.channel_nonce);
    Ok((pane, ProviderGrid { stream, apc, attachment: Some(crate::attach::Attachment::snapshot()) }))
}

impl ProviderGrid {
    async fn find(&mut self, pane: &Pane, name: &str) -> scratch::Result<(u16, u16)> {
        let Self { stream, attachment, apc } = self;
        timeout(Duration::from_secs(5), async {
            loop {
                let TerminalStreamFrame::Bytes(chunk) = stream.next_frame().await? else { return Err("The presentation closed".into()) };
                let mut block = pane.block.lock().unwrap();
                let live = if let Some(attach) = attachment.as_mut() {
                    let Some(screen) = attach.push(&chunk)? else { continue };
                    block.restore_terminal(screen.terminal.ok_or("The presentation sent no grid")?)?;
                    *attachment = None;
                    screen.live
                } else {
                    std::borrow::Cow::Borrowed(chunk.as_slice())
                };
                for event in apc.try_push(&live)? {
                    match event {
                        DemuxItem::Vt(bytes) => block.live_output(&bytes),
                        DemuxItem::Apc(control) => {
                            let _ = block.inline(control, pane.ctrl.client_id())?;
                        }
                    }
                }
                for row in 0..block.terminal.size().1 {
                    let text = block.terminal.viewport_row_text(u32::from(row));
                    if let Some((margin, _)) = text.split_once(name) {
                        return Ok::<_, Box<dyn std::error::Error>>(((margin.chars().count() + 3) as u16, row));
                    }
                }
            }
        })
        .await
        .map_err(|_| format!("The presentation did not show {name}"))?
    }
}

async fn folder_round_trip(pane: &Pane, folder: &str, root: &Path) -> scratch::Result {
    assert!(pane.can_copy_tree(true) && pane.can_copy_tree(false));
    let source = root.join("Site plans");
    let name = "Notes/Café.txt";
    let contents = b"Plans for Monday";
    fs::create_dir_all(source.join("Notes"))?;
    fs::create_dir(source.join("Blank"))?;
    fs::write(source.join(name), contents)?;
    let written = std::time::UNIX_EPOCH + Duration::from_secs(1_715_000_000);
    fs::File::open(source.join(name))?.set_modified(written)?;
    pane.upload_tree(source, folder.to_owned()).await?;
    let remote = Path::new(folder).join("Site plans");
    assert_eq!(fs::read(remote.join(name))?, contents);
    assert_eq!(fs::metadata(remote.join(name))?.modified()?, written);
    assert!(remote.join("Blank").is_dir());

    let to = root.join("Received");
    fs::create_dir(&to)?;
    let path = remote.to_str().unwrap();
    pane.download_tree(path.to_owned(), true, to.clone()).await?;
    let copy = to.join("Site plans");
    assert!(copy.join("Blank").is_dir());
    assert_eq!(fs::read(copy.join(name))?, contents);
    assert_eq!(fs::metadata(copy.join(name))?.modified()?, written);
    fs::write(copy.join(name), b"Local edit")?;
    let error = pane.download_tree(path.to_owned(), true, to).await.unwrap_err();
    assert_eq!(error, "That name is already in the destination folder.");
    assert_eq!(fs::read(copy.join(name))?, b"Local edit");
    assert_eq!(fs::read(remote.join(name))?, contents);
    assert!(pane.block.lock().unwrap().upload_progress.is_none());
    Ok(())
}

fn uploaded(dir: &Path, name: &str) -> std::io::Result<Option<PathBuf>> {
    for entry in dir.read_dir()? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_file() && entry.file_name() == name {
            return Ok(Some(entry.path()));
        }
        if kind.is_dir()
            && let Some(found) = uploaded(&entry.path(), name)?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}
