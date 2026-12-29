//! The private server runs one PTY. Compare the app's replica with an
//! independent reader that feeds the same protocol one byte at a time.

use super::*;
use std::os::fd::OwnedFd;

const PROGRAM: &str = r#"
import os, tty
tty.setraw(0)

def show(data):
    while data:
        data = data[os.write(1, data):]

show(b"\033[2J\033[Htrace-ready")
steps = [
    (b"A", b"\033[3J\033[2J\033[H" + b"".join(b"history-%02d\r\n" % i for i in range(40)) + b"primary:e"),
    (b"B", b"\xcc\x81"),
    (b"C", b"\033[?1049h\033[?2004h\033[?1h\033[2J\033[Heditor:\xe7\x95\x8c\033[2;1H\033[38;2;7;"),
    (b"D", b"19;31mTAIL\033[0m\033[3;1H\033_Ga=T,f=24,s=1,v=1,i=7,q=2;ESIz\033\\\033[4;1Himage-ready"),
    (b"E", b"\033[5;1Hdata-restored"),
    (b"FIN", b"\033[?1049l\033[?2004l\033[?1l\r\ncontrol-restored"),
]
for want, output in steps:
    for expected in want:
        if os.read(0, 1) != bytes([expected]):
            show(b"\r\nwrong-input")
            raise SystemExit(1)
    show(output)
if os.read(0, 1):
    show(b"\r\nextra-input")
"#;

fn helper_stream(server: &Server) -> (UnixStream, Child) {
    let (local, child) = std::os::unix::net::UnixStream::pair().unwrap();
    let input: OwnedFd = child.try_clone().unwrap().into();
    let output: OwnedFd = child.into();
    let addr = format!("unix://{}", server.dir.join("backend.sock").display());
    let helper = Command::new("/fixture/olo-rex-link")
        .args(["--", "/fixture/rex", "-S", &addr, "--autostart=false", "__internal", "dial-stdio"])
        .current_dir(&server.dir)
        .stdin(input)
        .stdout(output)
        .spawn()
        .unwrap();
    local.set_nonblocking(true).unwrap();
    (UnixStream::from_std(local).unwrap(), helper)
}

struct Reader {
    stream: TerminalDataStream<UnixStream>,
    demux: InlineApcDemuxer,
    block: BlockRuntime,
    sizes: Vec<(u16, u16)>,
}

impl Reader {
    async fn open(server: &Server, ctrl: &ControlClient, key: &BlockKey) -> Self {
        let ticket = ctrl.data_connect(&key.session_id, &key.block_id, "terminal", DATA_TERMINAL_SUBPROTOCOL).await.unwrap().payload.ticket;
        let transport = UnixStream::connect(server.dir.join("backend.sock")).await.unwrap();
        let mut stream = TerminalDataStream::connect_hello(transport, "localhost", &ticket).await.unwrap();
        let mut bytes = Vec::new();
        let mut framer = olo_rex_vt::SnapshotFramer::default();
        let end = 'snapshot: loop {
            let TerminalStreamFrame::Bytes(chunk) = stream.next_frame().await.unwrap() else { panic!("snapshot ended early") };
            assert!(bytes.len() + chunk.len() <= 8 << 20);
            let start = bytes.len();
            bytes.extend_from_slice(&chunk);
            for n in start + 1..=bytes.len() {
                if let Some(end) = framer.advance(&bytes[..n]).unwrap() {
                    break 'snapshot end;
                }
            }
        };
        let snapshot = olo_rex_vt::try_decode_snapshot_prefix(&bytes, true, Some(4 << 20)).unwrap().unwrap();
        assert_eq!(snapshot.consumed, end);
        let mut block = BlockRuntime::new(80, 24, &TerminalTheme::default());
        block.restore_terminal(snapshot.terminal).unwrap();
        let demux = InlineApcDemuxer::new(stream.welcome.channel_nonce);
        let mut reader = Self { stream, demux, block, sizes: Vec::new() };
        reader.feed(&bytes[end..]);
        reader
    }

    fn feed(&mut self, bytes: &[u8]) {
        for one in bytes.chunks(1) {
            for item in self.demux.try_push(one).unwrap() {
                match item {
                    DemuxItem::Vt(bytes) => self.block.live_output(&bytes),
                    DemuxItem::Apc(apc) => {
                        if let InlineApc::Resize { cols, rows, .. } = &apc {
                            self.sizes.push((*cols, *rows));
                        }
                        self.block.inline(apc, None).unwrap();
                    }
                }
            }
        }
    }

    async fn compare(&mut self, hub: &RexHub, key: &BlockKey, marker: &str) {
        let mut budget = 1 << 20;
        let visible = |t: &GhosttyTerminal| (0..u32::from(t.size().1)).any(|i| t.viewport_row_text(i).contains(marker));
        timeout(Duration::from_secs(10), async {
            while !visible(&self.block.terminal) {
                let TerminalStreamFrame::Bytes(bytes) = self.stream.next_frame().await.unwrap() else { panic!("reader lost the PTY") };
                assert!(bytes.len() <= budget);
                budget -= bytes.len();
                self.feed(&bytes);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("independent reader did not see {marker}"));
        until(marker, || shows(hub, key, marker).then_some(())).await;
        let block = hub.state.lock().unwrap().blocks[key].clone();
        let mut actual = block.lock().unwrap();
        let expected = &mut self.block;
        for b in [&mut *actual, &mut *expected] {
            assert!(b.paint_frame(Instant::now(), false).0.is_none());
            assert_eq!(b.frame.order.len(), usize::from(b.terminal.size().1));
        }
        assert_eq!(actual.terminal.size(), expected.terminal.size());
        assert_eq!(actual.terminal.active_screen(), expected.terminal.active_screen());
        assert_eq!(actual.terminal.active_cursor(), expected.terminal.active_cursor());
        assert_eq!(actual.terminal.scrollbar().history_rows(), expected.terminal.scrollbar().history_rows());
        for mode in [1, 2004, 2026] {
            assert_eq!(actual.terminal.dec_mode(mode), expected.terminal.dec_mode(mode));
        }
        for (a, b) in actual.frame.order.iter().zip(&expected.frame.order) {
            let a = &actual.frame.rows[a].row;
            let b = &expected.frame.rows[b].row;
            assert_eq!(a.cells, b.cells, "different cells on row {} at {marker}", a.viewport_y);
            assert_eq!((a.wrap, a.wrap_continuation), (b.wrap, b.wrap_continuation));
        }
        if marker == "image-ready" || marker == "data-restored" {
            for b in [&mut *actual, &mut *expected] {
                assert_eq!(b.terminal.kitty_image_rgba(7).unwrap().rgba, [17, 34, 51, 255]);
            }
        }
        if marker == "control-restored" {
            // Compare with one fixed transcript across builds. Two replicas
            // could agree even if the same line went missing in both.
            let mut lines: Vec<String> = (0..40).map(|i| format!("history-{i:02}")).collect();
            lines.extend(["primary:e\u{301}".to_owned(), marker.to_owned()]);
            for b in [&*actual, &*expected] {
                let terminal = &b.terminal;
                assert_eq!(terminal.size(), (62, 16));
                assert_eq!(terminal.active_cursor(), Some((16, 15)));
                assert_eq!(terminal.scrollbar().history_rows(), 26);
                let text = terminal.format(olo_rex_vt::FormatKind::Plain, false, true).unwrap();
                let got = text.lines().map(|line| line.trim_end().to_owned()).collect::<Vec<_>>();
                assert_eq!(got, lines);
            }
            eprintln!("Both replicas retained all 42 lines, including 26 rows of history.");
        }
        eprintln!("Both terminal readers reached {marker}.");
    }
}

async fn transfer(server: &Server, writer: &ControlClient, key: &BlockKey) {
    let expected = (0..1_048_589).map(|i| (i * 73 + 19) as u8).collect::<Vec<_>>();
    let file = server.dir.join("download.bin");
    std::fs::write(&file, &expected).unwrap();
    let endpoint = RexEndpoint::Unix(server.dir.join("backend.sock"));
    for retry in [false, true] {
        let reference = transfer_reference("download");
        let response = writer.terminal_download_begin(&key.session_id, &key.block_id, &reference, file.to_str().unwrap(), None).await.unwrap();
        let mut stream = olo_rex_client::open_bytes_stream(&endpoint, &response.payload.ticket.unwrap()).await.unwrap();
        let mut received = stream.read_chunk_until_eof().await.unwrap().unwrap();
        assert!(!received.is_empty() && received.len() < expected.len());
        assert_eq!(&expected[..received.len()], received);
        if !retry {
            assert!(stream.finish_transfer().await.is_err());
            continue;
        }
        while let Some(chunk) = stream.read_chunk_until_eof().await.unwrap() {
            assert!(received.len() + chunk.len() <= expected.len());
            received.extend_from_slice(&chunk);
        }
        stream.finish_transfer().await.unwrap();
        assert_eq!(received, expected);
    }
}

pub(super) async fn run(hub: &Arc<RexHub>, link: &Link, server: &Server, helper: bool) {
    let app = until("private client", || control(hub)).await;
    let created = app
        .session_create(
            Some("Trace"),
            Some(json!({
                "shell":"none","cwd":server.dir,"command":["/usr/bin/python3","-IB","-c",PROGRAM],"exit":{"on_completion":false}
            })),
        )
        .await
        .unwrap()
        .payload;
    let sid = created["session_id"].as_str().unwrap();
    let bid = created["initial_windows"][0]["block_ids"][0].as_str().unwrap();
    let key = until("private program", || {
        let state = hub.state.lock().unwrap();
        state.blocks.keys().find(|k| k.session_id == sid && k.block_id == bid).cloned()
    })
    .await;
    until("the raw PTY", || shows(hub, &key, "trace-ready").then_some(())).await;
    let (stream, mut child) = if helper {
        let (socket, helper) = helper_stream(server);
        (socket, Some(helper))
    } else {
        (UnixStream::connect(server.dir.join("backend.sock")).await.unwrap(), None)
    };
    let (writer, _events) = ControlClient::connect(stream, "localhost", olo_rex_client::ClientIdentity::a_test(), None).await.unwrap();
    assert_eq!(writer.keeps_typing_in_order(), helper);
    assert_eq!(writer.api_revision(), app.api_revision());
    writer.session_attach(sid).await.unwrap();
    let pid = writer.terminal_process(sid, bid).await.unwrap().payload.child.unwrap().pid;
    let mut reader = Reader::open(server, &writer, &key).await;
    reader.compare(hub, &key, "trace-ready").await;
    link.steer.throttle.store(32 * 1024, Ordering::SeqCst);
    app.terminal_resize(sid, bid, 62, 16, Some(9), Some(18)).await.unwrap();
    hub.send_input(&key, b"A".to_vec());
    reader.compare(hub, &key, "primary:e").await;
    assert!(reader.sizes.contains(&(62, 16)));
    assert!(reader.block.terminal.scrollbar().history_rows() >= 24);
    writer.terminal_write(sid, bid, "B").await.unwrap();
    reader.compare(hub, &key, "primary:e\u{301}").await;
    writer.send_terminal_write(sid, bid, "C").unwrap().await.unwrap();
    reader.compare(hub, &key, "editor:界").await;
    assert_eq!(reader.block.terminal.active_screen(), olo_rex_vt::ScreenKind::Alternate);
    assert!(reader.block.terminal.bracketed_paste_mode() && reader.block.terminal.dec_mode(1));
    hub.send_input(&key, b"D".to_vec());
    reader.compare(hub, &key, "image-ready").await;
    assert_eq!(reader.block.frame.rows[&reader.block.frame.order[1]].row.cells[0].fg, Some(olo_rex_vt::Rgb::new(7, 19, 31)));

    let live = link.cut_streams();
    assert!(live > 0);
    until("the application stream to close", || (link.steer.terminals_cut.load(Ordering::SeqCst) >= live).then_some(())).await;
    writer.terminal_write(sid, bid, "E").await.unwrap();
    reader.compare(hub, &key, "data-restored").await;
    assert!(control(hub).is_some_and(|c| c.same_connection(&app)));
    app.close();
    let replacement = until("a new application control connection", || control(hub).filter(|c| !c.same_connection(&app))).await;
    until("the original program on the new connection", || hub.writer_for_key(&key, Some(&replacement))).await;
    let mut queued = Vec::new();
    for letter in ["F", "I", "N"] {
        let response = writer.send_terminal_write(sid, bid, letter).unwrap();
        if helper {
            queued.push(response);
        } else {
            response.await.unwrap();
        }
    }
    for response in queued {
        response.await.unwrap();
    }
    reader.compare(hub, &key, "control-restored").await;
    assert_eq!(reader.block.terminal.active_screen(), olo_rex_vt::ScreenKind::Primary);
    assert!(!reader.block.terminal.bracketed_paste_mode() && !reader.block.terminal.dec_mode(1));
    transfer(server, &writer, &key).await;
    assert_eq!(replacement.terminal_process(sid, bid).await.unwrap().payload.child.unwrap().pid, pid);
    assert!(!shows(hub, &key, "extra-input"));
    eprintln!("Verified private terminal trace, helper={helper}, API {}.", writer.api_revision());
    writer.close();
    if let Some(helper) = &mut child {
        let _ = helper.kill();
        helper.wait().unwrap();
    }
}

/// Let the server finish a move, then lose the control reply while the
/// app's workspace worker is still waiting for it.
pub(super) async fn lost_transfer(hub: &Arc<RexHub>, link: &Link, server: &Server) {
    let app = until("the app's connection", || control(hub)).await;
    let original = session(hub, &app).await;
    let dest = app.session_create(Some("Destination"), None).await.unwrap().payload;
    let sibling = BlockKey { host_key: "local".into(), session_id: dest["session_id"].as_str().unwrap().into(), block_id: dest["initial_windows"][0]["block_ids"][0].as_str().unwrap().into() };
    until("the destination terminal", || hub.writer_for_key(&sibling, Some(&app))).await;
    let from = &original.session_id;
    let to = &sibling.session_id;
    let moved = BlockKey { session_id: to.clone(), ..original.clone() };
    let observer = observer(server, from).await;
    observer.session_attach(to).await.unwrap();
    app.session_new_window_with_focus(from, None, None, false).await.unwrap();
    let view = until("both source tabs", || {
        let state = hub.state.lock().unwrap();
        let view = state.hosts["local"].sessions.get(from)?;
        (view.windows.len() == 2).then(|| view.clone())
    })
    .await;
    let tab = &view.find_block(&original.block_id).unwrap().0.window_id;
    assert_eq!(view.active_window_id.as_ref(), Some(tab));

    let log = server.dir.join("moving-keys");
    hub.send_input(&original, format!("stty -echo; cat > {}\r", shell_quote(&log.to_string_lossy())).into_bytes());
    until("input recorder", || log.exists().then_some(())).await;
    hub.send_input(&original, b"before\r".to_vec());
    until("input before the transfer", || (std::fs::read(&log).unwrap() == b"before\n").then_some(())).await;
    let pid = async |key: &BlockKey| observer.terminal_process(&key.session_id, &key.block_id).await.unwrap().payload.child.unwrap().pid;
    let running = pid(&original).await;
    let untouched = pid(&sibling).await;

    link.steer.hold_transfer_answer.store(true, Ordering::SeqCst);
    let reply = hub.workspace_edit("local", &view, crate::workspace::Edit::Transfer { to: to.clone() }, None);
    tokio::pin!(reply);
    tokio::select! {
        result = &mut reply => panic!("The transfer finished before the test held its reply: {result:?}"),
        _ = until("the held transfer reply", || (link.steer.answers_held.load(Ordering::SeqCst) == 1).then_some(())) => {}
    }
    let left = observer.session_view(from).await.unwrap().payload;
    let right = observer.session_view(to).await.unwrap().payload;
    assert!(left.find_block(&original.block_id).is_none());
    assert_eq!(&right.find_block(&moved.block_id).unwrap().0.window_id, tab);
    app.close();
    // The two session events can precede the lost reply. If they confirmed
    // the move, the result must identify that exact tab and destination.
    if let Ok(result) = reply.await {
        assert_eq!(result["session_id"].as_str(), Some(to.as_str()));
        assert_eq!(result["window_id"].as_str(), Some(tab.as_str()));
    }
    let current = until("new control connection", || control(hub).filter(|c| !c.same_connection(&app))).await;
    until("the moved tab and the other two tabs", || {
        let state = hub.state.lock().unwrap();
        let sessions = &state.hosts["local"].sessions;
        let source = sessions.get(from)?;
        let dest = sessions.get(to)?;
        (source.revision >= left.revision
            && dest.revision >= right.revision
            && source.windows.len() == 1
            && dest.windows.len() == 2
            && source.find_block(&original.block_id).is_none()
            && &dest.find_block(&moved.block_id)?.0.window_id == tab
            && dest.find_block(&sibling.block_id).is_some()
            && !state.blocks.contains_key(&original))
        .then_some(())
    })
    .await;
    until("the moved terminal's new stream", || hub.writer_for_key(&moved, Some(&current))).await;
    assert!(hub.writer_for_key(&original, None).is_none());
    hub.send_input(&original, b"stale\r".to_vec());
    hub.send_input(&moved, b"after\r".to_vec());
    let input = until("input after the transfer", || {
        let contents = std::fs::read(&log).unwrap();
        contents.ends_with(b"after\n").then_some(contents)
    })
    .await;
    assert_eq!(input.as_slice(), b"before\nafter\n");
    assert_eq!(pid(&moved).await, running);
    assert_eq!(pid(&sibling).await, untouched);
    assert_eq!(link.steer.transfers.load(Ordering::SeqCst), 1);
    eprintln!("One transfer survived a lost reply. Both programs kept their PIDs and the old pane rejected input.");
}
