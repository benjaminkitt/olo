//! Wait for the first upload to finish, then stop during a
//! second file. Neither path belongs on the command line.
use super::*;
use tokio::io::{self, AsyncReadExt};
use tokio::net::{UnixListener, UnixStream};

pub(super) async fn exercise(hub: &RexHub, pane: &Pane, root: &Path) -> scratch::Result {
    let RexEndpoint::Unix(peer) = &pane.endpoint else { panic!("expected a private server") };
    assert!(peer.starts_with(root) && peer.file_name().unwrap() == "rex.sock");
    for stop in [true, false] {
        let reason = if stop { "stop" } else { "lost" };
        let first = root.join(format!("unfinished-{reason}.txt"));
        let second = root.join(format!("unfinished-{reason}.bin"));
        fs::write(&first, b"A complete first slot")?;
        fs::write(&second, vec![0x5a; 2 << 20])?;
        let socket = root.join(format!("{reason}.sock"));
        let listener = UnixListener::bind(&socket)?;
        let mut sender = pane.clone();
        sender.endpoint = RexEndpoint::Unix(socket);
        let (done, stopped) = oneshot::channel();
        let upload = Box::pin(sender.insert_files(vec![first.clone(), second.clone()]));
        let send = async {
            let answer = upload.await;
            let _ = done.send(());
            answer
        };
        let cut = Box::pin(async {
            let (mut client, _) = listener.accept().await?;
            let mut server = UnixStream::connect(peer).await?;
            io::copy_bidirectional(&mut client, &mut server).await?;

            let (mut client, _) = listener.accept().await?;
            let mut server = UnixStream::connect(peer).await?;
            let (a, mut b) = client.split();
            let (mut c, mut d) = server.split();
            // More than the handshake and one 64 KiB data frame.
            let mut limited = a.take(96 * 1024);
            tokio::select! {
                sent = io::copy(&mut limited, &mut d) => assert_eq!(sent?, 96 * 1024),
                closed = io::copy(&mut c, &mut b) => panic!("the second stream closed before interruption: {closed:?}"),
            }
            let id = pane.job_id().ok_or("No active upload")?;
            let screen = pane.ctrl.terminal_format(&pane.key.session_id, &pane.key.block_id, "text").await?.payload;
            assert!(!screen.contains("unfinished-"), "the first path arrived early");
            if stop {
                // Keep the connection open until Stop completes. Otherwise
                // a lost socket could look like a successful cancellation.
                hub.stop_transfer(&pane.key, id);
                stopped.await?;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        });
        let (result, cut) = timeout(Duration::from_secs(5), async { tokio::join!(send, cut) }).await?;
        cut?;
        let failure = result.unwrap_err();
        if stop {
            assert_eq!(failure, "Transfer cancelled.");
        } else {
            assert_ne!(failure, "Transfer cancelled.");
        }
        assert!(pane.job_id().is_none() && pane.block.lock().unwrap().upload_progress.is_none());
        pane.check()?;
        let line = pane.ctrl.terminal_format(&pane.key.session_id, &pane.key.block_id, "text").await?.payload;
        assert!(!line.contains("unfinished-"), "an interrupted batch reached the shell");
        assert_eq!(fs::read(first)?, b"A complete first slot");
        assert_eq!(fs::metadata(second)?.len(), 2 << 20);
    }
    println!("Interrupted second uploads before insertion");
    Ok(())
}
