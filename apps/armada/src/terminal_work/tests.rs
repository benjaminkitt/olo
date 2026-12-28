//! Release measurements on loopback peers. Durations are reported only.
//! Keep CI assertions on byte counts, rendering and input eligibility.
use super::*;
use crate::{term_sync, transport::test_rpc};
use olo_rex_vt::{GhosttyTerminal, RenderState, SnapshotFramer};
use std::os::unix::net::UnixListener;

const HANG_GUARD: Duration = Duration::from_secs(75);
const RATE: f64 = 345_262.0;
const RUNS: usize = 20;

#[test]
fn only_adjacent_updates_to_the_same_attachment_are_replaceable() {
    let lane = Lane::default();
    let (release, wait) = std::sync::mpsc::channel();
    let (send, recv) = std::sync::mpsc::channel();
    lane.submit(None, move || wait.recv_timeout(HANG_GUARD).unwrap());
    for (i, key) in [Some(1), Some(1), Some(2), None, Some(2), None, None].into_iter().enumerate() {
        let send = send.clone();
        lane.submit(key, move || send.send(i).unwrap());
    }
    release.send(()).unwrap();
    assert_eq!(std::array::from_fn(|_| recv.recv_timeout(HANG_GUARD).unwrap()), [1, 2, 3, 4, 5, 6]);
}

#[test]
fn a_superseded_read_cannot_finish_the_current_stream() {
    let mut reads = Reads::default();
    let (send, cancelled) = std::sync::mpsc::channel();
    let (armed, ready) = std::sync::mpsc::channel();
    reads.start(Some((1, "first".into())), move |stop, _| {
        assert!(stop.arm(move || send.send(()).unwrap()));
        armed.send(()).unwrap();
    });
    ready.recv_timeout(HANG_GUARD).unwrap();
    reads.start(Some((2, "next".into())), |_, _| {});
    cancelled.recv_timeout(HANG_GUARD).unwrap();
    reads.accepted(2, true, true);
    assert!(!reads.finished(1));
    assert!(reads.streaming("next"));
    assert!(reads.finished(2));
    assert!(!reads.streaming("next"));
}

#[test]
fn a_full_snapshot_after_fallback_allows_another_refresh() {
    let mut reads = Reads::default();
    reads.start(Some((1, "run".into())), |_, _| {});
    assert!(reads.streaming("run"));
    reads.accepted(1, true, false);
    assert!(!reads.streaming("run"));
}

fn attach_request(handle: &str) -> Request {
    Request::PtyAttach { tree_id: "t".into(), handle: handle.into(), cols: 80, rows: 24, present: Some(1), view_seq: Some(1) }
}

#[test]
fn a_full_local_listener_cannot_hold_the_next_host() {
    use std::os::fd::AsRawFd;
    const SWITCH_GUARD: Duration = Duration::from_secs(10);
    for live in [false, true] {
        let dir = crate::test_dir::TestDir::new("full-listener");
        let healthy = test_rpc::local_conn(&dir, test_rpc::MockRpcController::new());
        let mut full = (*healthy).clone();
        let ArmadaConn::LocalUnix { sock_path, .. } = &mut full else { unreachable!() };
        *sock_path = dir.join("full.sock");
        let listener = UnixListener::bind(&*sock_path).unwrap();
        // SAFETY: the descriptor is a listening socket owned by this test.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _filler = UnixStream::connect(&*sock_path).unwrap();
        let (began, started) = std::sync::mpsc::channel();
        let (done, switched) = std::sync::mpsc::channel();
        let mut reads = Reads::default();
        reads.start(None, move |stop, _| {
            let mut sync = term_sync::TermSync::default();
            crate::transport::BACKLOG.set(Some(began));
            let _ = read(&Arc::new(full), &stop, live.then(|| ask(80)), attach_request("a"), sync.decoder(), (80, 24));
            assert!(!stop.dispatched());
        });
        started.recv_timeout(SWITCH_GUARD).unwrap();
        reads.start(None, move |stop, _| {
            let _ = done.send(healthy.read_terminal(attach_request("b"), &stop).is_ok_and(|r| r.ok));
        });
        assert_eq!(switched.recv_timeout(SWITCH_GUARD), Ok(true), "the previous host still holds the reader");
    }
}

#[test]
fn ssh_session_refusal_keeps_switching_on_the_open_terminal_pipe() {
    use std::sync::atomic::Ordering::SeqCst;
    let host = test_rpc::MockRpcController::new();
    host.serve_attach.store(true, SeqCst);
    let conn = test_rpc::ssh_conn(host.clone());
    let _line = conn.open_navigation().unwrap();
    assert!(conn.ordered().call_reply(Request::DaemonStatus, crate::transport::ANSWER_WAIT).unwrap().ok);
    conn.call(Request::TreeList).unwrap();
    let terminal = host.routes.lock().unwrap()[0];
    for reason in [russh::ChannelOpenFailure::ResourceShortage, russh::ChannelOpenFailure::AdministrativelyProhibited] {
        host.set_refuse_sessions(Some(reason));
        for (live, handle) in [(true, "a"), (false, "a"), (false, "job:j")] {
            let mut sync = term_sync::TermSync::default();
            let before = host.envelopes.load(SeqCst);
            let request = if live {
                Request::PtyAttachPacked { tree_id: "t".into(), handle: handle.into(), cols: 80, rows: 24, present: Some(1), view_seq: Some(1) }
            } else {
                attach_request(handle)
            };
            let stop = Stop::default();
            let result = read(&conn, &stop, live.then(|| ask(80)), request, sync.decoder(), (80, 24));
            assert!(stop.dispatched());
            assert!(matches!(result, Ok(Ok((AttachAnswer::Snapshot { seq: Some(7), .. }, _, _)))), "{handle} lost its terminal");
            assert_eq!(host.envelopes.load(SeqCst), before + 1);
            assert_eq!(host.routes.lock().unwrap().last(), Some(&terminal));
        }
    }
}

#[test]
fn cancelling_during_ssh_open_never_starts_the_bridge() {
    use std::sync::atomic::Ordering::SeqCst;
    let host = test_rpc::MockRpcController::new();
    let conn = test_rpc::ssh_conn(host.clone());
    let (allow, wait) = tokio::sync::oneshot::channel();
    *host.hold_open.lock().unwrap() = Some(wait);
    let (done, finished) = std::sync::mpsc::channel();
    let mut reads = Reads::default();
    let opening = conn.clone();
    reads.start(None, move |stop, _| {
        let result = opening.open_terminal(&stop);
        done.send(result.is_err_and(|e| e.is_empty())).unwrap();
    });
    host.wait_until("session before confirmation", HANG_GUARD, |h| !h.sessions.lock().unwrap().is_empty());
    reads.cancel();
    assert_eq!(finished.recv_timeout(HANG_GUARD), Ok(true));
    allow.send(()).unwrap();
    host.wait_until("late confirmation to release its session", HANG_GUARD, |h| h.sessions.lock().unwrap()[0].closed);
    assert_eq!(host.streams_opened.load(SeqCst), 0);
    assert_eq!(host.envelopes.load(SeqCst), 0);
}

#[test]
fn ssh_does_not_replay_an_attach_after_the_host_accepts_it() {
    use std::sync::atomic::Ordering::SeqCst;
    let host = test_rpc::MockRpcController::new();
    let conn = test_rpc::ssh_conn(host.clone());
    let _line = conn.open_navigation().unwrap();
    assert!(conn.ordered().call_reply(Request::DaemonStatus, crate::transport::ANSWER_WAIT).unwrap().ok);
    conn.call(Request::TreeList).unwrap();
    let before = host.envelopes.load(SeqCst);
    host.preview.lock().unwrap().push_back(b"bad reply\n".to_vec());
    let mut sync = term_sync::TermSync::default();
    let stop = Stop::default();
    assert!(read(&conn, &stop, Some(ask(80)), attach_request("a"), sync.decoder(), (80, 24)).is_err());
    assert!(stop.dispatched());
    assert!(host.preview.lock().unwrap().is_empty());
    assert_eq!(host.envelopes.load(SeqCst), before);
    stop.cancel();
}

#[test]
fn cancelling_a_fallback_leaves_the_reply_slot_on_the_open_pipe() {
    use std::sync::atomic::Ordering::SeqCst;
    let host = test_rpc::MockRpcController::new();
    let conn = test_rpc::ssh_conn(host.clone());
    let _line = conn.open_navigation().unwrap();
    assert!(conn.ordered().call_reply(Request::DaemonStatus, crate::transport::ANSWER_WAIT).unwrap().ok);
    conn.call(Request::TreeList).unwrap();
    let before = host.envelopes.load(SeqCst);
    host.set_hold_replies(true);
    host.set_refuse_sessions(Some(russh::ChannelOpenFailure::ResourceShortage));
    let mut reads = Reads::default();
    let first = conn.clone();
    let (done, finished) = std::sync::mpsc::channel();
    reads.start(None, move |stop, _| {
        let result = first.read_terminal(attach_request("a"), &stop);
        done.send(result.is_err()).unwrap();
    });
    host.wait_until("the fallback request", HANG_GUARD, |h| h.envelopes.load(SeqCst) > before);
    reads.cancel();
    assert_eq!(finished.recv_timeout(HANG_GUARD), Ok(true));
    host.set_hold_replies(false);
    assert!(conn.ordered().call_reply(Request::DaemonStatus, crate::transport::ANSWER_WAIT).unwrap().ok);
    assert_eq!(host.envelopes.load(SeqCst), before + 2);
}

fn terminal(rows: usize, cols: u16, dense: bool) -> GhosttyTerminal {
    let mut term = GhosttyTerminal::new(cols, 50).unwrap();
    term.set_scrollback_lines(rows).unwrap();
    let mut v = 13133518u64;
    let mut text = Vec::new();
    for n in 0..rows + 50 {
        write!(text, "\x1b[38;5;{}m{n:05} \x1b[0m", 22 + n % 156).unwrap();
        for i in 8..cols {
            v ^= v << 13;
            v ^= v >> 7;
            v ^= v << 17;
            if dense && i % 12 == 0 {
                write!(text, "\x1b[38;5;{}m", v % 216).unwrap();
            }
            text.push(b" abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789./"[v as usize % 67]);
        }
        text.extend_from_slice(b"\x1b[0m\r\n");
    }
    text.extend_from_slice(b"Ready at prompt.");
    term.vt_write(&text);
    term
}

fn packets(bytes: &[u8], cols: u16) -> Vec<Vec<u8>> {
    let mut framing = SnapshotFramer::default();
    assert_eq!(framing.advance(bytes).unwrap(), Some(bytes.len()));
    let ready = framing.ready_end().unwrap();
    let header: wire::Start = Ok(wire::Base { pty_id: "run".into(), seq: 7, ended: false, cols, rows: 50, ready, total: bytes.len() });
    let mut first = serde_json::to_vec(&header).unwrap();
    first.push(b'\n');
    for part in bytes[..ready].chunks(wire::BLOCK) {
        wire::write_block(&mut first, part).unwrap();
    }
    let mut packets = vec![first];
    for part in bytes[ready..].chunks(wire::BLOCK) {
        let mut out = Vec::new();
        wire::write_block(&mut out, part).unwrap();
        packets.push(out);
    }
    packets
}

fn ask(cols: u16) -> wire::Attach {
    wire::Attach {
        target: wire::Terminal { tree_id: "t".into(), agent_id: "a".into(), pty_id: "run".into() },
        present: 1, view_seq: 1, cols, rows: 50,
    }
}

#[test]
fn visible_base_releases_input_before_history_only_if_contiguous() {
    let term = terminal(600, 160, true);
    let bytes = term.encode_snapshot().unwrap();
    let blocks = packets(&bytes, 160);
    assert!(blocks[0].len() < bytes.len() / 2);
    for seq in [8, 9] {
        let (client, mut host) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut sync = term_sync::TermSync::default();
        sync.show(Some(("t".into(), "a".into())));
        let n = sync.ask().unwrap();
        let decoder = sync.decoder();
        sync.pushed(Some("run"), Some(seq), term_sync::Change::Out(b"live".to_vec()));
        let stop = Stop::default();
        let read = stop.clone();
        let job = std::thread::spawn(move || live((client, Default::default()), ask(160), &read, decoder).unwrap().unwrap());
        let mut line = String::new();
        let mut reader = BufReader::new(host.try_clone().unwrap());
        reader.read_line(&mut line).unwrap();
        host.write_all(&blocks[0]).unwrap();
        let (AttachAnswer::Snapshot { pty_id, seq: at, bytes }, _, Some(mut history)) = job.join().unwrap() else { panic!("no base") };
        let dos = sync.answered(n, term_sync::Answer::Snapshot { pty_id, seq: at, bytes }, false);
        let mut screen = sync.take_ready().unwrap();
        assert!(screen.viewport_row_text(49).contains("Ready at prompt."));
        if seq == 9 {
            assert!(sync.input_pty().is_none());
            assert!(matches!(dos.last(), Some(term_sync::Do::Attach(_))));
            stop.cancel();
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
            continue;
        }
        assert_eq!(sync.input_pty(), Some("run"));
        screen.vt_write(b"live");
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| history.read(&stop));
            for part in &blocks[1..] {
                line.clear();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, "\"Received\"\n");
                host.write_all(part).unwrap();
            }
            worker.join().unwrap().unwrap();
        });
        assert!(screen.viewport_row_text(49).contains("prompt.live"));
        assert_eq!(screen.scrollbar().history_rows(), term.scrollbar().history_rows());
    }
}

fn unix(packets: Arc<Vec<Vec<u8>>>, dir: &crate::test_dir::TestDir) -> Arc<ArmadaConn> {
    let sock_path = dir.join("d.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(RUNS) {
            let mut stream = stream.unwrap();
            let mut input = BufReader::new(stream.try_clone().unwrap()).lines();
            input.next().unwrap().unwrap();
            for block in packets.iter() {
                if !matches!(input.next(), Some(Ok(_))) || stream.write_all(block).is_err() { break }
            }
        }
    });
    let user = olo_armada_proto::UserIdentity {
        handle: "test".into(), display_name: String::new(), email: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 },
    };
    Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT })
}

async fn paced(send: &mut quinn::SendStream, data: &[u8], rate: f64) -> bool {
    let start = tokio::time::Instant::now();
    let mut n = 0;
    for part in data.chunks(16 << 10) {
        n += part.len();
        tokio::time::sleep_until(start + Duration::from_secs_f64(n as f64 / rate)).await;
        if send.write_all(part).await.is_err() { return false }
    }
    true
}

fn quic(packets: Arc<Vec<Vec<u8>>>) -> Arc<ArmadaConn> {
    test_rpc::quic_files_conn(move |mut send, recv| {
        let packets = packets.clone();
        async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut input = BufReader::new(recv).lines();
            if input.next_line().await.ok().flatten().is_none() || input.next_line().await.ok().flatten().is_none() { return }
            for part in packets.iter() {
                if input.next_line().await.ok().flatten().is_none() || !paced(&mut send, part, RATE).await { return }
            }
            let _ = send.finish();
        }
    })
}

#[test]
#[ignore = "live: release benchmark on isolated Unix, SSH and paced QUIC peers"]
fn bench_fast_attach() {
    use olo_armada_proto::{AgentState, CliKind};
    let agents = (0..64).map(|id| serde_json::from_value(serde_json::json!({
        "agent_id": id.to_string(), "tree_id": "t", "handle": id.to_string(), "cli": CliKind::Codex,
        "state": AgentState::Working, "updated_at": 42, "last_message": "x".repeat(4096), "cwd": ".",
    })).unwrap()).collect();
    let listing = Arc::new(serde_json::to_vec(&ResponseData::Agents(agents)).unwrap());
    let redraw = b"\x1b[1;1H\x1b[36mworking...\x1b[0m".repeat(1024);
    println!("per attach, concurrent list decode={} bytes, replay={} bytes", listing.len(), redraw.len());
    for (rows, cols) in [(10_000, 160), (35_000, 220)] {
        let term = terminal(rows, cols, cols == 220);
        let capture = Instant::now();
        let bytes = term.encode_snapshot().unwrap();
        let capture = capture.elapsed();
        let packets = Arc::new(packets(&bytes, cols));
        println!("rows={rows} cols={cols} capture={capture:?} raw={} base_wire={} history_wire={}",
            bytes.len(), packets[0].len(), packets[1..].iter().map(Vec::len).sum::<usize>());
        for road in ["unix", "ssh", "quic"] {
            let dir = crate::test_dir::TestDir::new("base");
            let host = test_rpc::MockRpcController::new();
            let conn = match road {
                "unix" => unix(packets.clone(), &dir),
                "ssh" => test_rpc::ssh_conn(host.clone()),
                _ => quic(packets.clone()),
            };
            let (mut input, mut frame) = (Vec::new(), Vec::new());
            for i in 1..=RUNS {
                if road == "ssh" {
                    let count = if i == RUNS { packets.len() } else { 1 };
                    *host.preview.lock().unwrap() = packets[..count].to_vec().into();
                }
                let mut sync = term_sync::TermSync::default();
                sync.show(Some(("t".into(), "a".into())));
                let n = sync.ask().unwrap();
                let stop = Stop::default();
                let start = Instant::now();
                let listing = listing.clone();
                let lists = std::thread::spawn(move || serde_json::from_slice::<ResponseData>(&listing).unwrap());
                let socket = conn.open_terminal(&stop).unwrap().unwrap();
                sync.pushed(Some("run"), Some(8), term_sync::Change::Out(redraw.clone()));
                let (AttachAnswer::Snapshot { pty_id, seq, bytes }, _, Some(mut history)) = live(socket, ask(cols), &stop, sync.decoder()).unwrap().unwrap() else { panic!("no base") };
                let applied = sync.answered(n, term_sync::Answer::Snapshot { pty_id, seq, bytes }, false);
                let mut screen = sync.take_ready().unwrap();
                let [term_sync::Do::Load { .. }, term_sync::Do::Apply(term_sync::Change::Out(out))] = &applied[..] else { panic!("redraw lost") };
                screen.vt_write(out);
                assert_eq!(sync.input_pty(), Some("run"));
                input.push(start.elapsed());
                let mut render = RenderState::new().unwrap();
                render.update(&screen).unwrap();
                let visible = render.extract_rows(&render.colors().palette, false).unwrap();
                frame.push(start.elapsed());
                assert_eq!(visible[49].cells[0].codepoint, u32::from(b'R'));
                assert_eq!(visible[0].cells[0].codepoint, u32::from(b'w'));
                assert!(matches!(lists.join().unwrap(), ResponseData::Agents(agents) if agents.len() == 64));
                if i == RUNS {
                    history.read(&stop).unwrap();
                    assert_eq!(screen.scrollbar().history_rows(), term.scrollbar().history_rows());
                    println!("{road} rows={rows} complete={:?} history_rows={}", start.elapsed(), screen.scrollbar().history_rows());
                }
                stop.cancel();
            }
            input.sort();
            frame.sort();
            println!("{road} rows={rows} runs={RUNS} input_p50={:?} input_p95={:?} render_p50={:?} render_p95={:?}",input[9],input[18],frame[9],frame[18]);
        }
    }
}

#[test]
#[ignore = "live: pace a legacy QUIC reply beyond the old navigation timeout"]
fn bench_fast_attach_progress() {
    use olo_armada_proto::{RpcEnvelope, RpcReply};
    let bytes = terminal(10_000, 220, true).encode_snapshot().unwrap();
    let snapshot = Arc::new(wire::pack(&bytes));
    let (received, notice) = std::sync::mpsc::channel();
    let conn = test_rpc::quic_files_conn(move |mut send, recv| {
        let (snapshot, received) = (snapshot.clone(), received.clone());
        async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut reader = BufReader::new(recv).lines();
            if reader.next_line().await.ok().flatten().is_none() { return }
            while let Ok(Some(line)) = reader.next_line().await {
                let rpc: RpcEnvelope = serde_json::from_str(&line).unwrap();
                let attach = matches!(rpc.request, Request::PtyAttachPacked { .. });
                let data = if attach {
                    ResponseData::PtyPacked { pty_id: "run".into(), snapshot: (*snapshot).clone(), cols: 220, rows: 50, seq: 1, ended: false }
                } else { ResponseData::Ok };
                let mut reply = serde_json::to_vec(&RpcReply::ok(rpc.id, data)).unwrap();
                reply.push(b'\n');
                if attach {
                    received.send(reply.len()).unwrap();
                    if !paced(&mut send, &reply, RATE).await { return }
                } else if send.write_all(&reply).await.is_err() { return }
            }
        }
    });
    let line = conn.open_navigation().unwrap();
    let (lost, failed) = std::sync::mpsc::channel();
    line.lost(move |_| { let _ = lost.send(()); });
    let start = Instant::now();
    let reading = conn.clone();
    let job = std::thread::spawn(move || reading.call_reply(Request::PtyAttachPacked {
        tree_id: "t".into(), handle: "a".into(), cols: 220, rows: 50, present: Some(1), view_seq: Some(1),
    }));
    let len = notice.recv_timeout(HANG_GUARD).unwrap();
    let control = Instant::now();
    for req in [Request::TreeList, Request::AgentStop { tree_id: "t".into(), handle: "c".into(), tree_subtree: false },
        Request::AgentStart { tree_id: "t".into(), handle: "c".into() }] {
        assert!(conn.call_reply(req).unwrap().ok);
    }
    let control = control.elapsed();
    assert!(job.join().unwrap().unwrap().ok);
    assert!(conn.call_reply(Request::DaemonStatus).unwrap().ok);
    assert!(failed.try_recv().is_err());
    println!("legacy quic bytes={len} paced_rate={RATE} success={:?} list_stop_start={control:?} loss=0", start.elapsed());
}
