//! Two private Rex homes with separate mounts. Only the application
//! can reach both. Interrupt one data stream, leaving control connected.
use super::*;
use tokio::io::{self, AsyncReadExt};
use tokio::net::{UnixListener, UnixStream};

pub(super) async fn exercise(hub: &RexHub, root: &Path, source: &Pane, from: (u16, u16), original: &Path, data: &[u8]) -> scratch::Result {
    let server = scratch::Scratch::start().await?.ok_or("Missing second private server")?;
    assert_eq!(server.dir.parent(), Some(root));
    assert!(!original.starts_with(&server.dir));
    let (ctrl, _events) = server.connect().await?;
    assert_eq!(ctrl.api_revision(), source.ctrl.api_revision());
    let (sid, _, bid) = server.session(&ctrl, "Receiver").await?;
    ctrl.session_bootstrap("all", Some(&sid), None, &[]).await?;
    ctrl.block_creator_list().await?;
    let status = ctrl.server_status().await?.payload;
    assert_ne!(status.instance_id, source.server);
    let key = BlockKey { host_key: "receiver".into(), session_id: sid.clone(), block_id: bid };
    let view = ctrl.session_view(&sid).await?.payload;
    let mut host = HostRuntime::test_connected("receiver", HashMap::from([(sid.clone(), view)]));
    host.control = Some(ctrl.clone());
    host.server_status = Some(status);
    host.endpoint = Some(RexEndpoint::Unix(server.sock.clone()));
    {
        let mut state = hub.state.lock().unwrap();
        let block = BlockRuntime::new(80, 24, &state.active_theme());
        state.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        state.hosts.insert(key.host_key.clone(), host);
    }
    let shell = hub.file_pane(&key)?;
    let home = server.dir.join("home/Receiving");
    let inbox = home.join("Inbox");
    let subfolder = inbox.join("Parcel");
    fs::create_dir_all(&subfolder)?;
    let (target, to, stream) = Box::pin(browser(hub, &shell, &inbox, "Parcel")).await?;
    assert!(!target.local && target.can_drop() && !target.ctrl.same_connection(&source.ctrl));
    // The browser accepts the drop in its open folder, even over a
    // subfolder row. Tracker handles a drop on that row differently.
    let result = inbox.join(original.file_name().unwrap());
    for cut_source in [true, false] {
        let drag = source.begin_drag(from).await?;
        let (mut left, mut right) = (source.clone(), target.clone());
        let path = root.join(if cut_source { "source.sock" } else { "receiver.sock" });
        let listener = UnixListener::bind(&path)?;
        let endpoint = if cut_source { &mut left.endpoint } else { &mut right.endpoint };
        let RexEndpoint::Unix(peer) = std::mem::replace(endpoint, RexEndpoint::Unix(path)) else { panic!("unexpected network connection") };
        assert!(peer.starts_with(root) && peer.file_name().unwrap() == "rex.sock");
        let turn = Box::pin(right.drop_from(left, drag, to));
        let cut = Box::pin(cut_stream(listener, peer, cut_source));
        let (sent, cut) = timeout(Duration::from_secs(5), async { tokio::join!(turn, cut) }).await?;
        assert!(sent.is_err(), "reported a successful incomplete drop");
        cut?;
        assert!(source.check().is_ok() && target.check().is_ok());
        assert!(source.job_id().is_none() && target.job_id().is_none());
        assert!(source.block.lock().unwrap().upload_progress.is_none());
        assert!(target.block.lock().unwrap().upload_progress.is_none());
        let side = if cut_source { "source" } else { "destination" };
        assert!(fs::read(original)? == data, "the {side} cut changed the source");
        clean_after_cut(&home, &inbox, &subfolder, &result, side).await?;
        println!("Interrupted the {side} data stream");
    }

    let drag = source.begin_drag(from).await?;
    Box::pin(target.drop_from(source.clone(), drag, to)).await?;
    assert_eq!(fs::read(&result)?, data);
    assert_eq!(fs::metadata(&result)?.modified()?, fs::metadata(original)?.modified()?);
    assert_eq!(fs::read(original)?, data);
    assert_eq!(home.read_dir()?.count(), 1, "the drop left extra files beside Inbox");
    assert_eq!(inbox.read_dir()?.count(), 2, "the drop left extra files inside Inbox");
    assert!(subfolder.read_dir()?.next().is_none());
    assert!(source.job_id().is_none() && target.job_id().is_none());
    if ctrl.api_revision() >= 64 && ctrl.supports("com.superlogical.viewer.drop") {
        Box::pin(viewer_drop(hub, source, from, &target, &server.dir.join("home/Viewer.txt"))).await?;
        assert_eq!(fs::read(original)?, data);
    }
    stream.close_clean().await;
    ctrl.session_destroy(&sid).await?;
    println!("Checked interrupted data streams and a fresh drop");
    Ok(())
}

async fn viewer_drop(hub: &RexHub, source: &Pane, from: (u16, u16), target: &Pane, seed: &Path) -> scratch::Result {
    // Start with different content in the receiving home. The source
    // path is outside that server's mount namespace.
    fs::write(seed, b"Before transfer\n")?;
    let item = olo_rex_client::OpenItem { kind: "file".into(), name: "Viewer.txt".into(), path: seed.to_str().unwrap().into(), mime: Some("text/plain".into()), ..Default::default() };
    let opened = target.ctrl.session_open_items(&target.key.session_id, &target.key.block_id, &[item], 0).await?.payload;
    assert_eq!(opened.flavor, "com.superlogical.viewer.file");
    let (viewer, mut grid) = Box::pin(provider_grid(hub, target, &opened.block_id, "com.superlogical.viewer")).await?;
    assert!(viewer.can_drop() && !viewer.ctrl.same_connection(&source.ctrl));
    let to = grid.find(&viewer, "Before transfer").await?;
    let drag = source.begin_drag(from).await?;
    Box::pin(viewer.drop_from(source.clone(), drag, to)).await?;
    grid.find(&viewer, "ZZZZZZZZ").await?;
    assert_eq!(fs::read(seed)?.as_slice(), b"Before transfer\n");
    assert!(viewer.job_id().is_none() && source.job_id().is_none());
    grid.stream.close_clean().await;
    println!("Verified viewer content from another private browser");
    Ok(())
}

// The peer observes EOF independently of the client. It must never publish
// the name, and must remove its staging folder before we offer another file.
async fn clean_after_cut(home: &Path, inbox: &Path, parcel: &Path, result: &Path, side: &str) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut reported = false;
    loop {
        let mut extra = Vec::new();
        for dir in [home, inbox, parcel] {
            assert!(dir.symlink_metadata()?.is_dir(), "the {side} cut replaced {dir:?}");
            for entry in dir.read_dir()? {
                let path = entry?.path();
                assert_ne!(path.file_name(), result.file_name(), "the {side} cut published {path:?}");
                if path != inbox && path != parcel {
                    extra.push(path);
                }
            }
        }
        if extra.is_empty() {
            return Ok(());
        }
        if !reported {
            println!("Waiting for the receiver after the {side} cut: {extra:?}");
            reported = true;
        }
        assert!(Instant::now() < deadline, "the {side} cut left {extra:?}");
        sleep(Duration::from_millis(10)).await;
    }
}

async fn cut_stream(listener: UnixListener, peer: PathBuf, cut_source: bool) -> io::Result<()> {
    let (mut app, _) = listener.accept().await?;
    let mut host = UnixStream::connect(peer).await?;
    let (mut read, mut write) = if cut_source { (host.split(), app.split()) } else { (app.split(), host.split()) };
    // Forward the handshake and more than one whole 64 KiB chunk,
    // then drop the connection inside the 131,073-byte file.
    let mut limited = (&mut read.0).take(96 * 1024);
    tokio::select! {
        bytes = io::copy(&mut limited, &mut write.1) => assert_eq!(bytes?, 96 * 1024),
        closed = io::copy(&mut write.0, &mut read.1) => panic!("the peer stopped before the cut: {closed:?}"),
    }
    Ok(())
}
