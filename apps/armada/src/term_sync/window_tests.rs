//! The window's copy of an agent's terminal, or a job's, against a host whose attaches and
//! resizes are answered when the test says, in any order: what is shown is the host's screen.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use olo_armada_proto::{AgentState, AgentView, AuthLevel, CliKind, Request, ResponseData, RpcReply, ServerPush, UserIdentity};
use olo_kit::{MouseButton, View as _, WindowHandle, WindowOptions, point, px};
use olo_rex_vt::GhosttyTerminal;

use crate::transport::ArmadaConn;
use crate::{ArmadaApp, ClientConfig, Msg};

const WAIT: Duration = Duration::from_secs(60);

fn ask<R: Send + 'static>(window: &WindowHandle<ArmadaApp>, f: impl FnOnce(&mut ArmadaApp, &mut olo_kit::Cx<ArmadaApp>) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    window.update(move |app, cx| {
        let answer = f(app, cx);
        cx.after_flush(move |_| {
            let _ = tx.send(answer);
        });
    });
    rx.recv_timeout(WAIT).expect("the window's looper answers")
}

fn agent(handle: &str, state: AgentState) -> AgentView {
    serde_json::from_value(serde_json::json!({ "agent_id": handle, "handle": handle, "tree_id": "t", "cli": CliKind::Claude, "cwd": "/var/tmp", "state": state, "updated_at": 0 })).unwrap()
}

/// What a held ask is answered with: data, or a refusal's code.
type Held = Result<ResponseData, &'static str>;

/// The answers given, by kind and number ([`PtyHost::answer`]), and their bell.
type Answers = Arc<(Mutex<HashMap<(bool, usize), Held>>, Condvar)>;

/// A host answering each terminal attach and resize when the test says, by its number among
/// those of its kind (attaches `true`), in the order asked; anything else at once.
struct PtyHost {
    _listener: crate::projects::test_host::Host,
    asked: mpsc::Receiver<Request>,
    seen: Vec<Request>,
    answers: Answers,
    stop: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
    uploads: mpsc::Receiver<(String, std::os::unix::net::UnixStream)>,
}

impl PtyHost {
    fn new(sock: &std::path::Path) -> PtyHost {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::os::unix::net::UnixListener::bind(sock).unwrap();
        let (tx, asked) = mpsc::channel();
        let answers: Answers = Arc::default();
        let counts: Arc<[AtomicUsize; 2]> = Arc::default();
        let held = answers.clone();
        let stop: Arc<Mutex<Option<mpsc::Receiver<()>>>> = Arc::default();
        let gate = stop.clone();
        let (put, uploads) = mpsc::channel();
        let listener = crate::projects::test_host::listen(listener, move |listener| {
            for stream in listener.incoming().map_while(Result::ok) {
                let put = put.clone();
                let gate = gate.clone();
                let (tx, held, counts) = (tx.clone(), held.clone(), counts.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut out = stream.try_clone().unwrap();
                    let read_line_raw = |s: &mut std::os::unix::net::UnixStream| -> Option<String> {
                        use std::io::Read as _;
                        let mut buf = Vec::new();
                        let mut b = [0u8; 1];
                        loop {
                            match s.read(&mut b) {
                                Ok(0) => return (!buf.is_empty()).then(|| String::from_utf8_lossy(&buf).into_owned()),
                                Ok(_) => {
                                    if b[0] == b'\n' {
                                        if buf.last() == Some(&b'\r') {
                                            buf.pop();
                                        }
                                        return Some(String::from_utf8_lossy(&buf).into_owned());
                                    }
                                    buf.push(b[0]);
                                }
                                Err(_) => return None,
                            }
                        }
                    };
                    while let Some(s) = read_line_raw(&mut stream) {
                        if s.starts_with(olo_armada_proto::files::FILES_HEADER) {
                            let _ = put.send((s, out));
                            return;
                        }
                        let Ok(env) = serde_json::from_str::<olo_armada_proto::RpcEnvelope>(&s) else { return };
                        let kind = match &env.request {
                            Request::PtyAttach { .. } | Request::PtyAttachPacked { .. } => Some(true),
                            Request::PtyResize { .. } => Some(false),
                            _ => None,
                        };
                        let k = kind.map(|attach| counts[usize::from(attach)].fetch_add(1, Ordering::SeqCst));
                        let blocked = matches!(env.request, Request::AgentStop { .. } | Request::PtyDetach { .. }).then(|| gate.lock().unwrap().take()).flatten();
                        // (A window that has not read the host's status asks for its Activity so.)
                        let at_once = if matches!(env.request, Request::DeliveryList { .. }) { ResponseData::Deliveries(Vec::new()) } else { ResponseData::Ok };
                        let _ = tx.send(env.request);
                        if let Some(wait) = blocked {
                            wait.recv_timeout(WAIT).unwrap();
                            return;
                        }
                        let reply = match kind.zip(k) {
                            None => RpcReply::ok(env.id, at_once),
                            Some(key) => {
                                let (lock, came) = &*held;
                                let until = Instant::now() + Duration::from_secs(30);
                                let mut answers = lock.lock().unwrap();
                                let answer = loop {
                                    if let Some(answer) = answers.remove(&key) {
                                        break answer;
                                    }
                                    let left = until.saturating_duration_since(Instant::now());
                                    if left.is_zero() {
                                        return;
                                    }
                                    answers = came.wait_timeout(answers, left).unwrap().0;
                                };
                                match answer {
                                    Ok(data) => RpcReply::ok(env.id, data),
                                    Err("drop_reply") => return,
                                    Err(code) => RpcReply::err(env.id, code, "its program is in the middle of writing a sequence"),
                                }
                            }
                        };
                        if out.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        PtyHost { _listener: listener, asked, seen: Vec::new(), answers, uploads, stop }
    }

    fn answer(&self, attach: bool, k: usize, answer: Held) {
        let (lock, came) = &*self.answers;
        lock.lock().unwrap().insert((attach, k), answer);
        came.notify_all();
    }

    /// Attach `k` answered with `screen` (what was written to a terminal of 140 × 50, a size
    /// no view of the window has) as the host's snapshot of terminal `pty`, holding its
    /// changes up to `seq`.
    fn snapshot(&self, k: usize, pty: &str, screen: &str, seq: u64) {
        let mut term = GhosttyTerminal::new(140, 50).unwrap();
        term.vt_write(screen.as_bytes());
        let snapshot = term.encode_snapshot().unwrap();
        self.answer(true, k, Ok(ResponseData::PtyAttached { pty_id: pty.into(), snapshot, cols: 140, rows: 50, seq: Some(seq), ended: false }));
    }

    /// [`Self::snapshot`] of a terminal whose program had ended as it was attached, as a
    /// host that says so answers: packed where the app asked for it packed.
    fn last_screen(&self, k: usize, pty: &str, screen: &str, seq: u64, packed: bool) {
        let mut term = GhosttyTerminal::new(140, 50).unwrap();
        term.vt_write(screen.as_bytes());
        let snapshot = term.encode_snapshot().unwrap();
        self.answer(true, k, Ok(if packed {
            ResponseData::PtyPacked { pty_id: pty.into(), snapshot: olo_armada_proto::helm_preview::pack(&snapshot), cols: 140, rows: 50, seq, ended: true }
        } else {
            ResponseData::PtyAttached { pty_id: pty.into(), snapshot, cols: 140, rows: 50, seq: Some(seq), ended: true }
        }));
    }

    /// What has been asked, waiting up to `wait` for `until` to hold of it.
    fn seen_until(&mut self, wait: Duration, until: impl Fn(&[Request]) -> bool) -> &[Request] {
        let end = Instant::now() + wait;
        while !until(&self.seen) {
            match self.asked.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(request) => self.seen.push(request),
                Err(_) => break,
            }
        }
        while let Ok(request) = self.asked.try_recv() {
            self.seen.push(request);
        }
        &self.seen
    }

    /// Wait for at least `n` attach requests.
    fn attaches(&mut self, n: usize) -> usize {
        let seen = self.attaches_in(n, WAIT);
        assert!(seen >= n, "the host received {seen} of {n} expected terminal attaches");
        seen
    }

    /// The attaches asked, once `n` are or `wait` has passed: where fewer are to be asked,
    /// how many are by then.
    fn attaches_in(&mut self, n: usize, wait: Duration) -> usize {
        let count = |seen: &[Request]| seen.iter().filter(|r| matches!(r, Request::PtyAttach { .. } | Request::PtyAttachPacked { .. })).count();
        count(self.seen_until(wait, |seen| count(seen) >= n))
    }

    /// The sizes asked of the host, once `n` are (or `wait` has passed).
    fn resizes(&mut self, n: usize, wait: Duration) -> Vec<(u16, u16)> {
        let sizes = |seen: &[Request]| seen.iter().filter_map(|r| if let Request::PtyResize { cols, rows, .. } = r { Some((*cols, *rows)) } else { None }).collect::<Vec<_>>();
        sizes(self.seen_until(wait, |seen| sizes(seen).len() >= n))
    }
}

#[test]
fn a_terminal_host_stops_listening_when_dropped() {
    let dir = crate::test_dir::TestDir::new("term-host");
    let socket = dir.join("d.sock");
    let host = PtyHost::new(&socket);
    drop(host);
    assert!(std::os::unix::net::UnixStream::connect(socket).is_err(), "the old terminal host still accepted a connection");
}

/// The window, 1060 × 720, connected to a [`PtyHost`], its project `t` with `agents`.
fn window(name: &str, agents: &[&str]) -> (WindowHandle<ArmadaApp>, PtyHost, crate::test_dir::TestDir) {
    let dir = crate::test_dir::TestDir::new(name);
    let sock = dir.join("d.sock");
    let host = PtyHost::new(&sock);
    let user = UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
    let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
    let me = crate::config::LocalUserConfig { handle: "dana".into(), email: String::new(), display_name: "dana".into() };
    let config = ClientConfig { hosts: Vec::new(), active_host_id: None, user: me, ..Default::default() };
    let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 720.0), move |cx| ArmadaApp::with_config(None, config, cx));
    let agents: Vec<AgentView> = agents.iter().map(|h| agent(h, AgentState::Idle)).collect();
    ask(&window, move |app, cx| {
        app.conn = Some(conn);
        app.active_tree = Some("t".into());
        app.agents = agents;
        cx.invalidate();
    });
    (window, host, dir)
}

fn show(window: &WindowHandle<ArmadaApp>, handle: &str) {
    let handle = handle.to_owned();
    ask(window, move |app, cx| {
        app.selected_agent = Some(handle);
        app.sync_terminal_for_selected(cx);
        cx.invalidate();
    });
}

fn push(window: &WindowHandle<ArmadaApp>, push: ServerPush) {
    ask(window, move |app, cx| app.message(Msg::Push(Box::new(push)), cx));
}

/// The project's listing, with `agent` in it, applied as a refresh of the project shown.
fn listed(window: &WindowHandle<ArmadaApp>, agent: AgentView) {
    ask(window, move |app, cx| {
        let snap = crate::FullSnapshot { active_tree: Some("t".into()), agents: vec![agent], project_only: true, ..Default::default() };
        app.apply_snapshot(snap, false, cx);
    });
}

fn output(handle: &str, pty: &str, seq: u64, bytes: &[u8]) -> ServerPush {
    ServerPush::PtyOutput { tree_id: "t".into(), handle: handle.into(), bytes: bytes.to_vec(), pty_id: Some(pty.into()), seq: Some(seq) }
}

/// The copy's text (its lines' ends trimmed, blank ones left out) and size.
fn copy(window: &WindowHandle<ArmadaApp>) -> (String, (u16, u16)) {
    ask(window, |app, cx| {
        let t = app.terminal.read(cx);
        (t.copy_text().lines().map(str::trim_end).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"), t.copy_size())
    })
}

/// The copy's text once it is `text`, or what it is after `WAIT`.
fn copy_comes_to(window: &WindowHandle<ArmadaApp>, text: &str) -> String {
    let end = Instant::now() + WAIT;
    loop {
        let (now, _) = copy(window);
        if now == text || Instant::now() > end {
            return now;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the pane says over its screen, as agents read it.
fn pane_says(window: &WindowHandle<ArmadaApp>) -> Vec<String> {
    ask(window, |_, _| ());
    let nodes = olo_kit::lint::nodes(window);
    let Some(term) = nodes.iter().find(|n| n.role == "Terminal") else { return Vec::new() };
    nodes.iter().filter(|n| n.role == "Label" && n.x >= term.x && n.y >= term.y && n.x + n.width <= term.x + term.width + 1.0 && n.y + n.height <= term.y + term.height + 1.0).filter_map(|n| n.name.clone()).collect()
}

#[test]
fn a_lost_stop_answer_and_a_retired_session_never_replay_actions() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, host, _dir) = window("lost-stop", &["a"]);
    let (release, wait) = mpsc::channel();
    *host.stop.lock().unwrap() = Some(wait);
    let (done, drained) = mpsc::channel();
    ask(&window, move |app, cx| {
        app.run_daemon_action(Request::AgentStop { tree_id: "t".into(), handle: "a".into(), tree_subtree: false }, String::new(), cx);
        app.run_daemon_action(Request::AgentStart { tree_id: "t".into(), handle: "a".into() }, String::new(), cx);
        app.lifecycle.values().next().unwrap().submit(None, move || done.send(()).unwrap());
    });
    assert!(matches!(host.asked.recv_timeout(WAIT).unwrap(), Request::AgentStop { .. }));
    ask(&window, |app, _| app.conn.as_ref().unwrap().calls().retire());
    release.send(()).unwrap();
    drained.recv_timeout(WAIT).unwrap();
    assert!(host.asked.try_iter().all(|r| !matches!(r, Request::AgentStop { .. } | Request::AgentStart { .. })));
    window.close();
}

fn drain_commands(window: &WindowHandle<ArmadaApp>) {
    let (done, drained) = mpsc::channel();
    ask(window, move |app, _| app.conn.as_ref().unwrap().calls().terminal_commands.submit(None, move || done.send(()).unwrap()));
    drained.recv_timeout(WAIT).unwrap();
}

enum Refresh {
    Unchanged,
    OpenFailed,
    SnapshotRefused,
    ReplyLost,
    RecoveryLost,
}

fn refresh_while_resizing(outcome: Refresh) {
    let fail_open = matches!(outcome, Refresh::OpenFailed);
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, dir) = window("resize-refresh", &["lead"]);
    let conn = ask(&window, |app, _| {
        app.people.present(7);
        app.conn.clone().unwrap()
    });
    let _pipes = conn.open_navigation().unwrap();
    show(&window, "lead");
    assert_eq!(host.attaches(1), 1);
    host.snapshot(0, "run", "live", 1);
    let grid = host.resizes(1, WAIT)[0];
    for i in 0..6 {
        host.answer(false, i, Ok(ResponseData::Ok));
    }
    let resized = |seq, (cols, rows)| ServerPush::PtyResized {
        tree_id: "t".into(), handle: "lead".into(), pty_id: "run".into(), seq, cols, rows,
    };
    push(&window, resized(2, grid));
    drain_commands(&window);
    assert_eq!(copy(&window).1, grid);
    let first = host.seen.iter().find_map(|r| match r {
        Request::PtyAttach { view_seq, .. } => *view_seq,
        _ => None,
    }).unwrap();

    // Hold the new stream before open. The host still accepts commands
    // for the first visit on the original pipe.
    let (started, waiting) = mpsc::channel();
    let (release, held) = mpsc::channel();
    ask(&window, move |app, _| app.terminal_reads.start(None, move |_, _| {
        started.send(()).unwrap();
        let _ = held.recv_timeout(WAIT);
    }));
    waiting.recv_timeout(WAIT).unwrap();
    ask(&window, |app, cx| {
        app.message(Msg::ShowAgent("lead".into()), cx);
        assert!(app.term_sync.waiting() && app.term_sync.attached_to("run"));
        for (cols, rows, color) in [(90, 30, 17), (80, 24, 23)] {
            app.message(Msg::PtyResized(cols, rows), cx);
            app.message(Msg::PtyColors { foreground: [color, 11, 9], background: [0; 3], cursor: None, palette: vec![] }, cx);
        }
    });
    drain_commands(&window);
    let updates = |requests: &[Request]| requests.iter().filter_map(|req| match req {
        Request::PtyResize { view, cols: 80 | 90, rows, .. } => Some((*rows, view.as_ref().map(|v| (v.present, v.view_seq, v.pty_id.clone())))),
        Request::PtyColors { view, foreground: [color @ (17 | 23), 11, 9], .. } => Some((u16::from(*color), view.as_ref().map(|v| (v.present, v.view_seq, v.pty_id.clone())))),
        _ => None,
    }).collect::<Vec<_>>();
    let early = updates(host.seen_until(WAIT, |_| true));
    if fail_open {
        // Only new connects fail. The command pipe remains open.
        std::fs::rename(dir.join("d.sock"), dir.join("moved.sock")).unwrap();
    }
    release.send(()).unwrap();
    let expected = if fail_open {
        first
    } else {
        assert_eq!(host.attaches(2), 2);
        let next = host.seen.iter().rev().find_map(|r| match r {
            Request::PtyAttach { view_seq, .. } => *view_seq,
            _ => None,
        }).unwrap();
        assert!(next > first);
        if matches!(outcome, Refresh::ReplyLost | Refresh::RecoveryLost) {
            // The host accepted this visit. Only the reply stream dies.
            host.answer(true, 1, Err("drop_reply"));
            conn.probe().unwrap();
            let seen = host.seen_until(WAIT, |rs| {
                !updates(rs).is_empty() || rs.iter().any(|r| matches!(r, Request::PtyAttach { view_seq: Some(v), .. } if *v > next))
            });
            assert!(updates(seen).is_empty(), "lost reply sent settings to an obsolete visit: {:?}", updates(seen));
            let fresh = seen.iter().find_map(|r| match r {
                Request::PtyAttach { present: Some(7), view_seq: Some(v), tree_id, handle, cols: 0, rows: 0 }
                    if *v > next && tree_id == "t" && handle == "lead" => Some(*v),
                _ => None,
            }).expect("no fresh visit after a lost reply");
            if matches!(outcome, Refresh::RecoveryLost) {
                host.answer(true, 2, Err("drop_reply"));
                let until = Instant::now() + WAIT;
                while ask(&window, |app, _| {
                    assert_eq!(app.term_sync.attachment(), 3, "another automatic recovery");
                    app.term_sync.waiting()
                }) {
                    assert!(Instant::now() < until, "the recovery never ended");
                }
                drain_commands(&window);
                assert!(updates(host.seen_until(WAIT, |_| true)).is_empty());
                // A new request can recover without a retry loop.
                ask(&window, |app, cx| app.message(Msg::PtyResized(80, 24), cx));
                assert_eq!(host.attaches(4), 4);
                let latest = host.seen.iter().find_map(|r| match r {
                    Request::PtyAttach { view_seq: Some(v), .. } if *v > fresh => Some(*v),
                    _ => None,
                }).unwrap();
                host.snapshot(3, "run", "unchanged", 2);
                latest
            } else {
                host.snapshot(2, "run", "unchanged", 2);
                fresh
            }
        } else if matches!(outcome, Refresh::SnapshotRefused) {
            host.answer(true, 1, Err("snapshot_err"));
            next
        } else {
            host.snapshot(1, "run", "unchanged", 2);
            next
        }
    };
    let until = Instant::now() + WAIT;
    while ask(&window, |app, _| app.term_sync.waiting()) {
        assert!(Instant::now() < until, "the refresh never ended");
    }
    drain_commands(&window);
    let mut sent = updates(host.seen_until(WAIT, |_| true));
    sent.sort_by_key(|(value, _)| *value);
    let view = Some((7, expected, "run".to_owned()));
    assert!(early.is_empty(), "commands reached the host before the refresh opened: {early:?}");
    assert_eq!(sent, [(23, view.clone()), (24, view)]);
    assert_eq!(copy(&window).0, "live");
    push(&window, resized(3, (80, 24)));
    assert_eq!(copy(&window).1, (80, 24));
    // Later changes must use the same confirmed visit, including after
    // a failed open. This one comes from a real window layout.
    ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(980.0), px(620.0))));
    let until = Instant::now() + WAIT;
    let latest = loop {
        let next = ask(&window, |app, cx| app.terminal.read(cx).grid().unwrap());
        if next.0 != grid.0 { break next }
        assert!(Instant::now() < until, "the window did not resize");
    };
    let latest_view = |req: &Request| match req {
        Request::PtyResize { cols, rows, view: Some(v), .. } if (*cols, *rows) == latest => Some((v.present, v.view_seq, v.pty_id.clone())),
        _ => None,
    };
    let seen = host.seen_until(WAIT, |rs| rs.iter().find_map(latest_view).is_some());
    assert_eq!(seen.iter().find_map(latest_view), Some((7, expected, "run".to_owned())));
    push(&window, resized(4, latest));
    assert_eq!(copy(&window).1, latest);
    if matches!(outcome, Refresh::ReplyLost) {
        ask(&window, |app, cx| app.message(Msg::PtyColors {
            foreground: [31, 11, 9], background: [0; 3], cursor: None, palette: vec![],
        }, cx));
        drain_commands(&window);
        let seen = host.seen_until(WAIT, |_| true);
        assert!(seen.iter().any(|r| matches!(r, Request::PtyColors { view: Some(v), foreground: [31, 11, 9], .. }
            if v.present == 7 && v.view_seq == expected && v.pty_id == "run")));
        assert_eq!(host.attaches(3), 3);
    }
    if matches!(outcome, Refresh::Unchanged) {
        // Drag away and back before the host answers. Only the original
        // size should get through. The host has no resize event to send.
        show(&window, "lead");
        assert_eq!(host.attaches(3), 3);
        let before = host.seen.len();
        for (width, back) in [(900.0, false), (980.0, true)] {
            ask(&window, move |_, cx| cx.resize_window(olo_kit::size(px(width), px(620.0))));
            let until = Instant::now() + WAIT;
            while (ask(&window, |app, cx| app.terminal.read(cx).grid()) == Some(latest)) != back {
                assert!(Instant::now() < until, "the drag never reached {width}");
            }
        }
        host.snapshot(2, "run", "unchanged", 4);
        let until = Instant::now() + WAIT;
        while ask(&window, |app, _| app.term_sync.waiting()) {
            assert!(Instant::now() < until, "the second refresh never ended");
        }
        drain_commands(&window);
        let sizes = host.seen_until(WAIT, |_| true)[before..].iter().filter_map(|r| match r {
            Request::PtyResize { cols, rows, .. } => Some((*cols, *rows)),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(sizes, [latest]);
    }
    // A subsequent resize by another viewer must allow a click to
    // take the size back. A stuck pending resize suppresses that action.
    push(&window, resized(5, (60, 12)));
    assert!(ask(&window, |app, cx| app.terminal.read(cx).at_other_size()));
    window.close();
}

#[test]
fn an_unchanged_refresh_confirms_the_new_size_and_colors() {
    refresh_while_resizing(Refresh::Unchanged);
}

#[test]
fn a_failed_refresh_keeps_the_confirmed_visit_for_size_and_colors() {
    refresh_while_resizing(Refresh::OpenFailed);
}

#[test]
fn a_lost_refresh_reply_requires_a_fresh_visit_before_size_and_colors() {
    refresh_while_resizing(Refresh::ReplyLost);
}

#[test]
fn a_lost_recovery_waits_for_a_new_request_without_using_the_old_visit() {
    refresh_while_resizing(Refresh::RecoveryLost);
}

#[test]
fn a_host_still_confirms_the_visit_when_it_cannot_encode_the_snapshot() {
    refresh_while_resizing(Refresh::SnapshotRefused);
}

#[test]
fn a_held_detach_cannot_delay_another_hosts_resize() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut old, dir) = window("detach-elsewhere", &["lead"]);
    let (release, held) = mpsc::channel();
    *old.stop.lock().unwrap() = Some(held);
    ask(&window, |app, _| app.people.present(7));
    show(&window, "lead");
    assert_eq!(old.attaches(1), 1);
    old.snapshot(0, "run", "old", 1);
    assert_eq!(copy_comes_to(&window, "old"), "old");
    old.answer(false, 0, Ok(ResponseData::Ok));
    ask(&window, |app, _| app.detach_agent_pty());
    assert!(old.seen_until(WAIT, |rs| rs.iter().any(|r| matches!(r, Request::PtyDetach { .. })))
        .iter().any(|r| matches!(r, Request::PtyDetach { .. })));
    let sock_path = dir.join("b.sock");
    let mut healthy = PtyHost::new(&sock_path);
    ask(&window, move |app, _| {
        let user = app.conn.as_ref().unwrap().user().clone();
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        app.people.present(8);
    });
    show(&window, "lead");
    assert_eq!(healthy.attaches(1), 1);
    healthy.snapshot(0, "new", "healthy", 1);
    assert_eq!(copy_comes_to(&window, "healthy"), "healthy");
    let seen = healthy.resizes(1, Duration::from_secs(10));
    release.send(()).unwrap();
    healthy.answer(false, 0, Ok(ResponseData::Ok));
    assert_eq!(seen.len(), 1, "the second host waited for the first host's detach");
    ask(&window, |app, _| {
        app.conn.as_ref().unwrap().calls().retire();
        app.detach_agent_pty();
    });
    drain_commands(&window);
    assert!(!healthy.seen_until(WAIT, |_| true).iter().any(|r| matches!(r, Request::PtyDetach { .. })));
    window.close();
}

#[test]
fn queued_size_and_colors_cannot_reach_a_later_visit() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("old-grid", &["a", "b"]);
    ask(&window, |app, _| app.people.present(7));
    show(&window, "b");
    host.snapshot(0, "old", "first", 1);
    assert_eq!(host.resizes(1, WAIT).len(), 1);
    for i in 0..8 {
        host.answer(false, i, Ok(ResponseData::Ok));
    }
    let guard = Instant::now() + WAIT;
    while ask(&window, |app, _| app.resizing.is_some()) {
        assert!(Instant::now() < guard, "initial resize did not finish");
    }
    let (release, held) = mpsc::channel();
    ask(&window, move |app, cx| {
        app.conn.as_ref().unwrap().calls().terminal_commands.submit(None, move || held.recv_timeout(WAIT).unwrap());
        app.ask_resize(80, 24, cx);
        assert!(app.resizing.is_some());
        app.message(Msg::PtyColors { foreground: [19, 11, 9], background: [0; 3], cursor: None, palette: vec![] }, cx);
    });
    show(&window, "a");
    assert_eq!(host.attaches(2), 2);
    show(&window, "b");
    let mut screen = GhosttyTerminal::new(120, 40).unwrap();
    screen.vt_write(b"returned");
    host.answer(true, 2, Ok(ResponseData::PtyAttached { pty_id: "new".into(), seq: Some(1), snapshot: screen.encode_snapshot().unwrap(), cols: 120, rows: 40, ended: false }));
    assert_eq!(copy_comes_to(&window, "returned"), "returned");
    let (end, drained) = mpsc::channel();
    ask(&window, move |app, _| app.conn.as_ref().unwrap().calls().terminal_commands.submit(None, move || end.send(()).unwrap()));
    release.send(()).unwrap();
    drained.recv_timeout(WAIT).unwrap();
    let commands = host.seen_until(WAIT, |_| true);
    assert!(!commands.iter().any(|r| matches!(r, Request::PtyResize { cols: 80, rows: 24, .. } | Request::PtyColors { foreground: [19, 11, 9], .. })));
    host.snapshot(1, "other", "stale", 1);
    window.close();
}

#[test]
fn two_held_attaches_do_not_delay_stop_and_start() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("controls", &["a", "b", "c"]);
    let _line = ask(&window, |app, _| app.conn.as_ref().unwrap().open_navigation().unwrap());
    show(&window, "a");
    assert_eq!(host.attaches(1), 1);
    show(&window, "b");
    assert_eq!(host.attaches(2), 2);
    ask(&window, |app, cx| {
        app.run_daemon_action(Request::AgentStop { tree_id: "t".into(), handle: "c".into(), tree_subtree: false }, String::new(), cx);
        app.run_daemon_action(Request::AgentStart { tree_id: "t".into(), handle: "c".into() }, String::new(), cx);
    });
    let seen = host.seen_until(WAIT, |requests| requests.iter().any(|r| matches!(r, Request::AgentStart { .. })));
    let actions = seen.iter().filter_map(|r| match r {
        Request::AgentStop { .. } => Some("stop"),
        Request::AgentStart { .. } => Some("start"),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(actions, ["stop", "start"]);
    host.snapshot(0, "a", "stale", 1);
    host.snapshot(1, "b", "ready", 1);
    assert_eq!(copy_comes_to(&window, "ready"), "ready");
    window.close();
}

/// Output the host wrote after its snapshot was taken can reach the app before the
/// snapshot does, and output already in it too: shown once each, in order. A size another
/// window gave the host is the copy's, said over the pane, and a press there takes this
/// window's back. A number missing asks for the snapshot again. (Unnumbered, the first was
/// lost and the second written twice, and the copy kept its own size with the host's
/// status line drawn rows above its foot, till a resize had the program draw everything,
/// request 56.)
#[test]
fn a_terminal_shown_is_its_hosts_whatever_reached_the_window_first() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-order", &["a"]);
    show(&window, "a");
    assert_eq!(host.attaches(1), 1);
    push(&window, output("a", "p1", 4, b"hello "));
    push(&window, output("a", "p1", 5, b"world"));
    assert_eq!(copy(&window).0, "", "what was pushed was written before the snapshot came");
    host.snapshot(0, "p1", "hello ", 4);
    assert_eq!(copy_comes_to(&window, "hello world"), "hello world");
    // (The snapshot's 140 × 50 made the view's, as the host tells it was.)
    let ours = host.resizes(1, WAIT);
    assert_eq!(ours.len(), 1, "the view's size never asked");
    let ours = ours[0];
    host.answer(false, 0, Ok(ResponseData::Ok));
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 6, cols: ours.0, rows: ours.1 });
    assert_eq!(copy(&window).1, ours);
    assert_eq!(pane_says(&window), Vec::<String>::new());

    // (Another window's size: the copy's, said, and taken back by a press in the pane.)
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 7, cols: 60, rows: 12 });
    assert_eq!(copy(&window).1, (60, 12), "the copy kept a size the host no longer had");
    assert_eq!(pane_says(&window), ["At another window’s size: click or type here to fit it"]);
    // (In a band the pane lends it: no row of the screen under it, its first row below.
    // It stood over the first rows in a narrow pane, for as long as the person read on.)
    let nodes = olo_kit::lint::nodes(&window);
    let term = nodes.iter().find(|n| n.role == "Terminal").expect("the terminal is drawn").clone();
    let said = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some("At another window’s size: click or type here to fit it")).expect("the notice is read");
    let (first, _) = ask(&window, |app, cx| {
        let scale = cx.scale_factor();
        app.terminal.read(cx).row_grid(scale)
    });
    assert!(said.y + said.height <= term.y + first, "the notice stands over the screen's first row: its foot at {}, the row's top at {}", said.y + said.height - term.y, first);
    let at = point(px(term.x + term.width / 2.0), px(term.y + term.height / 2.0));
    ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(WAIT).expect("the display thread takes the press");
    ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(WAIT).expect("the display thread takes the release");
    assert_eq!(host.resizes(2, WAIT), [ours, ours], "a press in the pane didn't take its size back");

    // (Change 8 never came: asked again.)
    push(&window, output("a", "p1", 9, b"!"));
    assert_eq!(host.attaches(2), 2, "a number missing asked nothing");
    window.close();
}

/// An attach can name the terminal after its request is already on screen.
/// The button and the command belong to the same card.
#[test]
fn an_unread_request_keeps_its_command_when_the_terminal_arrives() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-card", &["sam"]);
    show(&window, "sam");
    assert_eq!(host.attaches(1), 1);
    let request = serde_json::from_value(serde_json::json!({
        "approval_id": "ap1", "tool": "Bash", "command": "make test", "summary": "Run the tests?",
        "raw_box": "", "raised_at": 0, "choices": [], "words_from": "hook", "unread": true
    })).unwrap();
    push(&window, ServerPush::AgentUpdated(agent("sam", AgentState::WaitingApproval(request))));
    let check = || {
        let nodes = olo_kit::lint::nodes(&window);
        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Answer in Terminal")));
        assert!(nodes.iter().any(|n| n.role == "Document" && n.value.as_deref() == Some("$ make test")), "the card lost the command");
    };
    check();
    host.snapshot(0, "p1", "ready", 1);
    assert_eq!(copy_comes_to(&window, "ready"), "ready");
    check();
    window.close();
}

/// Rows changed quickly: another agent's screen never shows under this one's output, and an
/// answer asked before the last is never loaded over it, whatever order they come in.
/// (The copy was written over, and answers loaded as they came, an older last.)
#[test]
fn an_agent_shown_is_never_drawn_over_another_or_an_older_answer() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-cross", &["a", "b"]);
    show(&window, "a");
    host.attaches(1);
    show(&window, "b");
    assert_eq!(host.attaches(2), 2);
    push(&window, output("b", "pb", 2, b"-two"));
    assert_eq!(copy(&window).0, "", "b's output was written before its screen came");
    host.snapshot(1, "pb", "bee", 1);
    assert_eq!(copy_comes_to(&window, "bee-two"), "bee-two");
    host.snapshot(0, "pa", "aye", 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(copy(&window).0, "bee-two", "a's answer, come late, was shown in b's place");

    // (a, b and a again, each asked before the next is chosen (so the host numbers them in
    // that order: each is a connection of its own): the last asked is shown, the first
    // come last.)
    show(&window, "a");
    assert_eq!(host.attaches(3), 3);
    show(&window, "b");
    assert_eq!(host.attaches(4), 4);
    show(&window, "a");
    assert_eq!(host.attaches(5), 5);
    host.snapshot(4, "pa", "new", 1);
    assert_eq!(copy_comes_to(&window, "new"), "new");
    host.snapshot(3, "pb", "bee", 1);
    host.snapshot(2, "pa", "old", 0);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(copy(&window).0, "new", "an older answer was loaded over the newer");
    window.close();
}

/// A host that can't give a screen yet (its program in the middle of writing a sequence a
/// second and more) is asked again when the program next writes, and the pane says so
/// meanwhile, quietly, not in red on the status line. (It said "snapshot_err: invalid
/// value" in red for 20 s and showed the last agent's screen till a resize.)
#[test]
fn a_screen_not_given_yet_is_asked_again_when_its_program_writes() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-refused", &["a"]);
    show(&window, "a");
    host.attaches(1);
    host.answer(true, 0, Err("snapshot_err"));
    let end = Instant::now() + WAIT;
    while pane_says(&window).is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(pane_says(&window), ["a’s screen is shown when its program next writes."]);
    assert_eq!(ask(&window, |app, _| app.toast.clone()), None, "said on the status line");
    push(&window, output("a", "p1", 7, b" now"));
    assert_eq!(host.attaches(2), 2, "its program's next write asked nothing");
    host.snapshot(1, "p1", "shown", 6);
    assert_eq!(copy_comes_to(&window, "shown now"), "shown now");
    assert_eq!(pane_says(&window), Vec::<String>::new());
    window.close();
}

/// Wait for the window to process every pending attach reply.
fn answered_all(window: &WindowHandle<ArmadaApp>) {
    olo_kit::lint::until_drawn(window, "the host to answer the terminal attach", |app, _| app.term_sync.asked.is_none());
}

/// The same agent shown again while its copy is in step (a press on its row, Show Agent): what
/// its program wrote after the host took the new snapshot, come first, is on the screen once
/// the snapshot is in; and that ask refused leaves the screen as it is, with nothing said over
/// it. (The snapshot was loaded over it and nothing asked for it, a screen wrong till its
/// program wrote again, request 56; refused, the pane said its screen was still to come.)
#[test]
fn the_same_agent_shown_again_keeps_what_its_program_wrote_meanwhile() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-again", &["a"]);
    show(&window, "a");
    host.attaches(1);
    host.snapshot(0, "p1", "hello", 4);
    assert_eq!(copy_comes_to(&window, "hello"), "hello");
    show(&window, "a");
    assert_eq!(host.attaches(2), 2, "shown again, nothing was asked");
    push(&window, output("a", "p1", 5, b" world"));
    host.snapshot(1, "p1", "hello", 4);
    answered_all(&window);
    assert_eq!(copy(&window).0, "hello world", "what was written after the snapshot was lost");
    show(&window, "a");
    assert_eq!(host.attaches(3), 3);
    host.answer(true, 2, Err("snapshot_err"));
    answered_all(&window);
    assert_eq!(pane_says(&window), Vec::<String>::new(), "a screen in step was said to be still to come");
    push(&window, output("a", "p1", 6, b"!"));
    assert_eq!(copy(&window).0, "hello world!");
    window.close();
}

/// However much is pushed while the snapshot is asked for, one attach waits at a time: past
/// what is kept, it is shown, and asked again once, when the one waiting is answered, and not
/// again once a whole one is in. (A terminal flooding over a slow link must not ask in a
/// loop, nor leave the pane blank.)
#[test]
fn one_attach_waits_at_a_time_whatever_is_pushed_meanwhile() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-flood", &["a"]);
    show(&window, "a");
    host.attaches(1);
    // Read the ID on the looper after all earlier pushes. A new attach
    // gets its ID before a worker sends the request to the host.
    let attachment = || ask(&window, |app, _| app.term_sync.attachment());
    let first = attachment();
    // (20 MiB, more than is kept, in 64 KiB writes after the snapshot that will come.)
    let chunk = vec![b'y'; 64 << 10];
    push(&window, output("a", "p1", 1, b"!"));
    let last = 1 + (20 << 20) / chunk.len() as u64;
    for seq in 2..=last {
        let pushed = output("a", "p1", seq, &chunk);
        window.update(move |app, cx| app.message(Msg::Push(Box::new(pushed)), cx));
    }
    assert_eq!(attachment(), first, "asked again while one waited");
    assert_eq!(host.attaches_in(2, Duration::ZERO), 1);
    host.snapshot(0, "p1", "so far", 0);
    assert_eq!(copy_comes_to(&window, "so far!"), "so far!", "the screen lost the first change or applied bytes after the gap");
    assert_eq!(host.attaches(2), 2, "what was let go of was never asked for again");
    let second = attachment();
    assert_ne!(first, second);
    // (Its program writing on while the snapshot is asked: what it wrote after it applied
    // from the kept, and nothing asked again for it.)
    push(&window, output("a", "p1", last + 1, b" then"));
    host.snapshot(1, "p1", "whole", last);
    assert_eq!(copy_comes_to(&window, "whole then"), "whole then");
    push(&window, output("a", "p1", last + 2, b"!"));
    assert_eq!(copy_comes_to(&window, "whole then!"), "whole then!");
    assert_eq!(attachment(), second, "asked again with the copy whole");
    assert_eq!(host.attaches_in(3, Duration::ZERO), 2);
    window.close();
}

#[test]
fn an_ansi_replay_places_text_on_the_hosts_last_line() {
    let _lint = olo_kit::lint::Lint::new();
    let mut copies = Vec::new();
    for packed in [false, true] {
        let (window, mut host, _dir) = window("term-replay", &["a"]);
        if packed {
            ask(&window, |app, _| {
                let mut status = crate::projects::test_host::status(true);
                status.helm_preview = olo_armada_proto::helm_preview::VERSION;
                app.status = Some(status);
            });
        }
        show(&window, "a");
        assert_eq!(host.attaches(1), 1);
        // The first cursor move stops at the host's last row. The
        // second overwrites the same line. A taller copy shows both.
        let bytes = b"\x1b[999;1Hold\x1b[19;1Hnew";
        let answer = if packed {
            ResponseData::PtyPacked { pty_id: "run".into(), snapshot: olo_armada_proto::helm_preview::pack(bytes), cols: 73, rows: 19, seq: 1, ended: false }
        } else {
            ResponseData::PtyAttached { pty_id: "run".into(), snapshot: bytes.to_vec(), cols: 73, rows: 19, seq: Some(1), ended: false }
        };
        host.answer(false, 0, Ok(ResponseData::Ok));
        host.answer(true, 0, Ok(answer));
        answered_all(&window);
        copies.push(copy(&window));
        window.close();
    }
    assert_eq!(copies, vec![("new".to_owned(), (73, 19)); 2]);
}

/// The host resizes before taking the snapshot. Even a resize corrected
/// as soon as the snapshot arrives makes the program reflow twice.
#[test]
fn switching_terminals_attaches_at_the_new_panes_size() {
    use crate::message_row::{MessageFrom::Agent, MessageMsg};

    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-switch", &["a", "b", "shell"]);
    ask(&window, |app, _| app.agents[2].cli = CliKind::Command);
    let grid = || ask(&window, |app, cx| app.terminal.read(cx).grid().unwrap());
    let draft = |text: &'static str| {
        ask(&window, move |app, cx| {
            app.agent_message.field.update(cx, |field, cx| field.set_text(text, cx));
            app.message(Msg::Message(MessageMsg::Typed(Agent)), cx);
        });
    };
    // Only the window resize while the shell is showing should need a resize RPC.
    host.answer(false, 0, Ok(ResponseData::Ok));
    let visit = |host: &mut PtyHost, handle: &'static str, n| {
        ask(&window, move |app, cx| app.message(Msg::ShowAgent(handle.into()), cx));
        assert_eq!(host.attaches(n), n);
        let (who, cols, rows) = host.seen.iter().rev().find_map(|r| match r {
            Request::PtyAttach { handle, cols, rows, .. } => Some((handle, *cols, *rows)),
            _ => None,
        }).unwrap();
        assert_eq!(who, handle);
        let (w, h) = if (cols, rows) == (0, 0) { grid() } else { (cols, rows) };
        let snapshot = GhosttyTerminal::new(w, h).unwrap().encode_snapshot().unwrap();
        host.answer(true, n - 1, Ok(ResponseData::PtyAttached { pty_id: handle.into(), snapshot, cols: w, rows: h, seq: Some(1), ended: false }));
        answered_all(&window);
        (cols, rows)
    };

    visit(&mut host, "b", 1);
    let agent = grid();
    let peer = visit(&mut host, "a", 2);
    let shell = visit(&mut host, "shell", 3);
    let command = grid();
    assert!(command.1 > agent.1);
    let empty = visit(&mut host, "a", 4);
    draft("first\nsecond\nthird");
    visit(&mut host, "shell", 5);
    let multiline = visit(&mut host, "a", 6);
    assert!(grid().1 < agent.1, "the draft should borrow rows locally");

    visit(&mut host, "shell", 7);
    ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(980.0), px(620.0))));
    let until = Instant::now() + WAIT;
    while grid() == command {
        assert!(Instant::now() < until, "the Command pane never resized");
    }
    let smaller_command = grid();
    // Keep the shell visible until its resize reaches the host. Leaving
    // before dispatch cancels it, as the held-command test checks.
    assert_eq!(host.resizes(1, WAIT), [smaller_command]);
    let resized = visit(&mut host, "a", 8);
    draft("");
    let smaller = grid();
    assert!(smaller.0 < agent.0 && smaller.1 < agent.1);
    assert_eq!([peer, empty, multiline, resized], [agent, agent, agent, smaller]);
    assert_eq!(shell, command);
    assert_eq!(ask(&window, |app, _| app.resize_asks), 1);
    window.close();
}

#[test]
fn attaching_a_picture_to_a_draft_leaves_the_hosts_terminal_alone() {
    use crate::attachments::{AttachFor, AttachMsg};
    use crate::message_row::{MessageFrom::Agent, MessageMsg};
    use crate::transfers::Clipboard;

    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-chip", &["a"]);
    show(&window, "a");
    host.attaches(1);
    host.snapshot(0, "p1", "ready", 1);
    copy_comes_to(&window, "ready");
    let ours = host.resizes(1, WAIT);
    assert_eq!(ours.len(), 1);
    host.answer(false, 0, Ok(ResponseData::Ok));
    let (cols, rows) = ours[0];
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 2, cols, rows });
    let acknowledged = || {
        let until = Instant::now() + WAIT;
        while ask(&window, |app, _| app.resizing.is_some()) {
            assert!(Instant::now() < until, "the resize was never acknowledged");
        }
    };
    acknowledged();
    let before = ask(&window, |app, cx| {
        app.agent_message.field.update(cx, |f, cx| f.set_text("Check the picture", cx));
        app.message(Msg::Message(MessageMsg::Typed(Agent)), cx);
        let (key, _) = app.draft_owner_of(Agent).unwrap();
        let picture = Clipboard::Picture { mime: "image/png".into(), bytes: vec![0; 170_000] };
        app.message(Msg::Attach(AttachMsg::Pasted(AttachFor::Bar(Agent), key, picture)), cx);
        (app.resize_asks, app.term_sync.attachment())
    });
    let pane = ask(&window, |app, cx| app.terminal.read(cx).grid().unwrap());
    assert_eq!(pane.0, cols);
    assert!(pane.1 < rows, "the picture took no space in the pane");
    let requests = || ask(&window, |app, _| (app.resize_asks, app.term_sync.attachment()));
    assert_eq!(requests(), before, "adding the picture resized or reattached the terminal");
    push(&window, output("a", "p1", 3, b" now"));
    assert_eq!(copy_comes_to(&window, "ready now"), "ready now");
    ask(&window, |app, cx| {
        assert_eq!(app.agent_message.field.read(cx).text(), "Check the picture");
        assert_eq!(app.message_attached(Agent).files().len(), 1);
        assert!(app.terminal.read(cx).is_locked());
        assert!(!app.terminal.read(cx).at_other_size());
    });
    ask(&window, |app, cx| {
        app.agent_message.field.update(cx, |f, cx| f.set_text("Check the picture\nand the text", cx));
        app.message(Msg::Message(MessageMsg::Typed(Agent)), cx);
    });
    assert_eq!(ask(&window, |app, cx| app.terminal.read(cx).attach_grid()), (cols, rows));
    assert_eq!(requests(), before, "typing a second line changed the host's terminal");
    // A taller window at the same width must still be recognised.
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 4, cols, rows: rows + 10 });
    assert!(ask(&window, |app, cx| app.terminal.read(cx).at_other_size()), "the picture hid another viewer's size");
    let term = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Terminal").unwrap();
    let at = point(px(term.x + term.width / 2.0), px(term.y + term.height / 2.0));
    for down in [true, false] {
        ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
    }
    assert_eq!(host.resizes(2, WAIT), [(cols, rows), (cols, rows)]);
    host.answer(false, 1, Ok(ResponseData::Ok));
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 5, cols, rows });
    acknowledged();

    // The window shrinks while the picture is attached. Remove the
    // picture and the second line before the host answers the resize.
    ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(1060.0), px(620.0))));
    let asked = host.resizes(3, WAIT);
    assert_eq!(asked.len(), 3);
    let (width, height) = asked[2];
    assert_eq!(width, cols);
    assert!(height < rows);
    let before = requests();
    ask(&window, |app, cx| {
        app.message(Msg::Attach(AttachMsg::Remove(AttachFor::Bar(Agent), 0)), cx);
        app.agent_message.field.update(cx, |f, cx| f.set_text("Check the picture", cx));
        app.message(Msg::Message(MessageMsg::Typed(Agent)), cx);
    });
    assert_eq!(ask(&window, |app, cx| app.terminal.read(cx).grid()), Some((width, height)));
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 6, cols: width, rows: height });
    host.answer(false, 2, Ok(ResponseData::Ok));
    acknowledged();
    assert_eq!(requests(), before, "removing the picture changed the host's terminal");
    window.close();
}

/// A box raised over the terminal takes rows of its pane, none of the host's terminal: no
/// resize as it comes or goes (each was a repaint of its program, a box drawn whole cut,
/// and another size for every other window showing it); and one resize of the window's at
/// a time, its latest size asked when the last is answered.
#[test]
fn a_box_raised_resizes_nothing_and_one_resize_waits_at_a_time() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-lent", &["a"]);
    show(&window, "a");
    host.attaches(1);
    host.snapshot(0, "p1", "ready", 1);
    copy_comes_to(&window, "ready");
    // (The copy's 140 × 50 made the view's: answered, the copy is the host's.)
    let ours = host.resizes(1, WAIT);
    assert_eq!(ours.len(), 1);
    host.answer(false, 0, Ok(ResponseData::Ok));
    let (cols, rows) = ours[0];
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 2, cols, rows });
    let boxed: olo_armada_proto::ApprovalBox = serde_json::from_value(serde_json::json!({
        "approval_id": "ap1", "shown_whole": true, "tool": "Bash", "command": "make test", "summary": "Run make test", "raw_box": "", "raised_at": 0,
        "choices": [{ "index": 1, "label": "Yes", "changes_mode": false, "safe_once": true, "is_reject": false }, { "index": 2, "label": "No", "changes_mode": false, "safe_once": false, "is_reject": true }]
    }))
    .unwrap();
    let mut asking = agent("a", AgentState::WaitingApproval(boxed));
    asking.updated_at = 1;
    push(&window, ServerPush::AgentUpdated(asking));
    let end = Instant::now() + WAIT;
    while !olo_kit::lint::nodes(&window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Allow Once")) {
        assert!(Instant::now() < end, "no box drawn");
        std::thread::sleep(Duration::from_millis(20));
        ask(&window, |_, _| ());
    }
    let mut answered = agent("a", AgentState::Working);
    answered.updated_at = 2;
    push(&window, ServerPush::AgentUpdated(answered));
    assert_eq!(host.resizes(2, Duration::from_millis(500)), [(cols, rows)], "a box raised or gone resized the host's terminal");

    // (The window made smaller three times while the first resize waits: one asked, then
    // the latest.)
    for (w, h) in [(1000.0, 680.0), (960.0, 640.0), (900.0, 600.0)] {
        ask(&window, move |_, cx| cx.resize_window(olo_kit::size(px(w), px(h))));
        std::thread::sleep(Duration::from_millis(100));
    }
    let asked = host.resizes(3, Duration::from_millis(500));
    assert_eq!(asked.len(), 2, "a resize asked while one waited: {asked:?}");
    host.answer(false, 1, Ok(ResponseData::Ok));
    let asked = host.resizes(3, WAIT);
    assert_eq!(asked.len(), 3, "the latest size never asked: {asked:?}");
    let latest = ask(&window, |app, cx| app.terminal.read(cx).grid());
    assert_eq!(Some(asked[2]), latest, "the size asked last wasn't the window's latest");
    window.close();
}

/// How many of the copy's top rows the pane leaves out, once it is `n`, or what it is
/// after `WAIT`.
fn left_out_comes_to(window: &WindowHandle<ArmadaApp>, n: u16) -> u16 {
    let end = Instant::now() + WAIT;
    loop {
        let now = ask(window, |app, cx| app.terminal.read(cx).rows_left_out());
        if now == n || Instant::now() > end {
            return now;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A copy taller than its pane (another window's size, rows lent) shows its program's
/// first lines while it has written no further, and its foot, where a harness has its
/// input, once it has; and the row its cursor is on before what is under it, where the
/// pane can't hold both. (Drawn from its foot always, an agent just started showed only
/// the empty rows under its lines, an alert over it, ARMADA-HOST-4 C.)
#[test]
fn a_copy_taller_than_its_pane_shows_what_its_program_wrote() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-taller", &["a"]);
    show(&window, "a");
    host.attaches(1);
    host.snapshot(0, "p1", "ready", 1);
    copy_comes_to(&window, "ready");
    let ours = host.resizes(1, WAIT);
    host.answer(false, 0, Ok(ResponseData::Ok));
    let (cols, rows) = ours[0];
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 2, cols, rows });
    let (first, row) = ask(&window, |app, cx| {
        let scale = cx.scale_factor();
        app.terminal.read(cx).row_grid(scale)
    });
    // (Another window's size, 12 rows taller: drawn once it is said over the pane.)
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 3, cols, rows: rows + 12 });
    let end = Instant::now() + WAIT;
    while pane_says(&window).is_empty() {
        assert!(Instant::now() < end, "the copy at another window's size was never drawn");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ask(&window, |app, cx| app.terminal.read(cx).rows_left_out()), 0, "its program's first line was left out above the pane");
    // (The rows of the band the words take above the screen: as many fewer shown.)
    let (below_band, _) = ask(&window, |app, cx| {
        let scale = cx.scale_factor();
        app.terminal.read(cx).row_grid(scale)
    });
    let band = ((below_band - first) / row).round() as u16;
    // (Written on its last row: its foot in view.)
    push(&window, output("a", "p1", 4, format!("\x1b[{};1Hinput>", rows + 12).as_bytes()));
    assert_eq!(left_out_comes_to(&window, 12 + band), 12 + band, "its last row, where its input is, was under the pane");
    // (Its cursor gone up to its sixth row, its last row still written: the pane can't
    // hold both, and its cursor's row is kept.)
    push(&window, output("a", "p1", 5, b"\x1b[6;1H"));
    assert_eq!(left_out_comes_to(&window, 5), 5, "the row the person types on was left out for what is under it");
    window.close();
}

/// Change `seq` of job `j1`'s terminal (`pty`), what its program wrote.
fn job_output(pty: &str, seq: u64, bytes: &[u8]) -> ServerPush {
    ServerPush::PtyOutput { tree_id: "t".into(), handle: olo_armada_proto::job_handle("j1"), bytes: bytes.to_vec(), pty_id: Some(pty.into()), seq: Some(seq) }
}

/// The Jobs view's copy of the terminal shown live: its text and size, as [`copy`]'s.
fn job_copy(window: &WindowHandle<ArmadaApp>) -> (String, (u16, u16)) {
    ask(window, |app, cx| {
        let t = app.jobs_pane.output.read(cx);
        (t.copy_text().lines().map(str::trim_end).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"), t.copy_size())
    })
}

fn job_copy_comes_to(window: &WindowHandle<ArmadaApp>, text: &str) -> String {
    let end = Instant::now() + WAIT;
    loop {
        let (now, _) = job_copy(window);
        if now == text || Instant::now() > end {
            return now;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn job_visits_use_numbers_or_keep_legacy_requests_in_order() {
    let _lint = olo_kit::lint::Lint::new();
    for version in [0, olo_armada_proto::helm_preview::LIVE_VERSION] {
        let (window, mut host, _dir) = window("job-visits", &[]);
        ask(&window, move |app, _| {
            app.status = Some(olo_armada_proto::DaemonStatus { helm_preview: version, ..crate::projects::test_host::status(true) });
        });
        show_jobs(&window);
        assert_eq!(host.attaches(1), 1);
        ask(&window, |app, cx| {
            app.jobs_pane.let_go();
            cx.invalidate();
        });
        host.snapshot(0, "run", "first", 1);
        assert_eq!(host.attaches(2), 2);
        let commands = host.seen_until(WAIT, |seen| seen.iter().any(|r| matches!(r, Request::PtyDetach { .. })));
        let visits: Vec<_> = commands.iter().filter_map(|r| match r {
            Request::PtyAttach { present: Some(7), view_seq, .. } => Some((true, *view_seq)),
            Request::PtyDetach { present: 7, view_seq, .. } => Some((false, *view_seq)),
            _ => None,
        }).collect();
        if version == 0 {
            assert_eq!(visits, [(true, None), (false, None), (true, None)]);
        } else {
            let attaches: Vec<_> = visits.iter().filter_map(|(attach, n)| if *attach { *n } else { None }).collect();
            let leave = visits.iter().find(|(attach, _)| !attach).unwrap().1.unwrap();
            assert!(attaches[0] < leave && leave < attaches[1]);
        }
        host.snapshot(1, "run", "second", 2);
        assert_eq!(job_copy_comes_to(&window, "second"), "second");
        window.close();
    }
}

/// A job's terminal shown live in the Jobs view is its host's as an agent's is: what its
/// program wrote after the host's snapshot, come first, and what is already in it, shown
/// once each in order; a size another window gave the host, the copy's; a number missing,
/// the snapshot asked again. (Written as it came, the first was lost under the snapshot and
/// the second written twice, and the copy kept its own size: ARMADA-HOST-8 B-2's found.)
#[test]
fn a_jobs_terminal_shown_live_is_its_hosts_whatever_reached_the_window_first() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-sync-job", &[]);
    let job: olo_armada_proto::JobRecord = serde_json::from_value(serde_json::json!({
        "job_id": "j1", "tree_id": "t", "requested_by": "@dana", "name": "migrate", "command": ["sh", "migrate"], "cwd": "/var/tmp", "status": "running", "created_at": 1, "tty": true
    }))
    .unwrap();
    ask(&window, move |app, cx| {
        app.people.present(7);
        app.jobs = vec![job];
        app.jobs_pane.chosen = Some("j1".into());
        app.command("tab.board", cx);
        app.board_pane.view = crate::board::BoardView::Jobs;
        cx.invalidate();
    });
    assert_eq!(host.attaches(1), 1, "the job's terminal was never asked for");
    push(&window, job_output("p1", 4, b"hello "));
    push(&window, job_output("p1", 5, b"world"));
    assert_eq!(job_copy(&window).0, "", "what was pushed was written before the snapshot came");
    host.snapshot(0, "p1", "hello ", 4);
    assert_eq!(job_copy_comes_to(&window, "hello world"), "hello world");
    // (The snapshot's 140 × 50 made the view's, as the host tells it was.)
    let ours = host.resizes(1, WAIT);
    assert_eq!(ours.len(), 1, "the view's size never asked");
    let ours = ours[0];
    host.answer(false, 0, Ok(ResponseData::Ok));
    let resized = |seq, (cols, rows)| ServerPush::PtyResized { tree_id: "t".into(), handle: olo_armada_proto::job_handle("j1"), pty_id: "p1".into(), seq, cols, rows };
    push(&window, resized(6, ours));
    assert_eq!(job_copy(&window).1, ours);
    push(&window, resized(7, (60, 12)));
    assert_eq!(job_copy(&window).1, (60, 12), "the copy kept a size the host no longer had");
    // (Change 8 never came: asked again.)
    push(&window, job_output("p1", 9, b"!"));
    assert_eq!(host.attaches(2), 2, "a number missing asked nothing");
    window.close();
}

fn painted(window: &WindowHandle<ArmadaApp>) -> String {
    // The resize request can reach the host during the frame that
    // installs the snapshot. Read the painter after that frame.
    ask(window, |_, _| ());
    ask(window, |app, cx| app.terminal.read(cx).painted_line())
}

/// The writer can pause indefinitely between writes. Advance the
/// synchronized output deadline only when the test asks for it.
fn hold_redraw(window: &WindowHandle<ArmadaApp>) {
    ask(window, |app, cx| app.terminal.update(cx, |t, _| t.redraw_time = Some(Instant::now())));
}

/// A second attach can arrive after the program has begun erasing its screen.
/// Its answer and the writes following it must leave a whole frame on screen.
#[test]
fn a_refresh_during_a_redraw_keeps_the_last_complete_screen() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-redraw", &["ana"]);
    show(&window, "ana");
    host.snapshot(0, "p1", "ready", 4);
    assert_eq!(host.resizes(1, WAIT).len(), 1);
    host.answer(false, 0, Ok(ResponseData::Ok));
    assert_eq!(painted(&window), "ready");
    hold_redraw(&window);
    show(&window, "ana");
    assert_eq!(host.attaches(2), 2);
    push(&window, output("ana", "p1", 5, b"\x1b[?2026h\x1b[2J\x1b[Hpart"));
    assert_eq!(painted(&window), "ready");
    host.snapshot(1, "p1", "ready", 4);
    answered_all(&window);
    assert!(ask(&window, |app, _| app.term_sync.asked.is_none()));
    assert_eq!(painted(&window), "ready", "another attach blanked the pane during synchronized output");
    push(&window, output("ana", "p1", 6, b" two\x1b[?2026l"));
    assert_eq!(painted(&window), "part two");

    // A repeat answer from before a resize must leave the new grid
    // and the scrollback the person is reading intact.
    show(&window, "ana");
    assert_eq!(host.attaches(3), 3);
    push(&window, output("ana", "p1", 7, " history\r\n".repeat(80).as_bytes()));
    push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "ana".into(), pty_id: "p1".into(), seq: 8, cols: 80, rows: 24 });
    let before = copy(&window);
    assert!(before.0.starts_with("part two") && before.1 == (80, 24));
    host.snapshot(2, "p1", "part two", 6);
    answered_all(&window);
    assert!(ask(&window, |app, _| app.term_sync.asked.is_none()));
    assert_eq!(copy(&window), before);
    window.close();
}

/// A slow display can get the end of one frame and the start of another
/// together. It must show the completed one even if the writer pauses there.
#[test]
fn a_refresh_between_two_updates_shows_the_completed_one() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-between", &["ana"]);
    hold_redraw(&window);
    show(&window, "ana");
    host.snapshot(0, "p1", "ready", 4);
    assert_eq!(host.resizes(1, WAIT).len(), 1);
    host.answer(false, 0, Ok(ResponseData::Ok));
    assert_eq!(painted(&window), "ready");
    // A program can print an example of the escape, or put it in
    // its title. Only a real mode change starts another update.
    let mut seen = Vec::new();
    let mut seq = 5;
    push(&window, output("ana", "p1", seq, b"\x1b[?2026h\x1b[2J\x1b[Hfirst\x1b[?20"));
    assert_eq!(painted(&window), "ready");
    for bytes in [
        &b"26l\x1b[?2026h\x1b[2J\x1b[Hsecond ?2026h"[..],
        b"\x1b[?2026l\x1b[?2026h\x1b[2J\x1b[Hthird ?2026l",
        b"\x1b[?2026l\x1b[?2026h\x1b[2J\x1b[Hfourth\x1b]2;sample ?2026h\x07",
        b"\x1b[?2026l\x1b[?25;02026h\x1b[2J\x1b[Hfifth",
        b"\x1b[?2026l\x1b[?2026h\x1b[2J\x1b[?2026h\x1b[Hsixth",
    ] {
        seq += 1;
        push(&window, output("ana", "p1", seq, bytes));
        seen.push(painted(&window));
    }
    assert_eq!(seen, ["first", "second ?2026h", "third ?2026l", "fourth", "fifth"]);
    push(&window, output("ana", "p1", seq + 1, b"\x1b[?2026l"));
    assert_eq!(painted(&window), "sixth");
    push(&window, output("ana", "p1", seq + 2, b"\x1b[?20"));
    push(&window, output("ana", "p1", seq + 3, b"26h\x1b[H\x1b[2Jno end"));
    assert_eq!(painted(&window), "sixth");
    ask(&window, |app, cx| app.terminal.update(cx, |t, cx| {
        t.redraw_time = Some(t.redraw_time.unwrap() + Duration::from_secs(2));
        t.message(crate::terminal_view::TermMsg::Wake, cx);
    }));
    assert_eq!(painted(&window), "no end", "a missing end mark froze the pane");
    window.close();
}

#[test]
fn a_refresh_cannot_publish_a_broken_snapshot_or_rewind_a_new_run() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-run", &["ana"]);
    show(&window, "ana");
    host.snapshot(0, "p1", "ready", 4);
    assert_eq!(host.resizes(1, WAIT).len(), 1);
    host.answer(false, 0, Ok(ResponseData::Ok));
    show(&window, "ana");
    assert_eq!(host.attaches(2), 2);
    let old = ask(&window, |app, _| app.term_sync.attachment());
    let mut view = agent("ana", AgentState::Idle);
    view.pty_id = Some("p2".into());
    view.updated_at = 10;
    push(&window, ServerPush::AgentUpdated(view));
    assert_eq!(painted(&window), "", "the previous run was visible under the new one");
    ask(&window, move |app, cx| {
        let late = crate::AttachAnswer::Snapshot { pty_id: "p1".into(), seq: Some(5), bytes: b"old".to_vec() };
        app.message(Msg::Attached(Arc::downgrade(app.conn.as_ref().unwrap()), old, "t".into(), "ana".into(), late, None, false), cx);
        assert_eq!(app.current_agent_ref().unwrap().pty_id.as_deref(), Some("p2"));
    });
    host.snapshot(1, "p1", "old", 5);
    assert_eq!(host.attaches(3), 3);
    host.answer(true, 2, Ok(ResponseData::PtyAttached { pty_id: "p2".into(), snapshot: b"GHOSTSNP\x01\0".to_vec(), cols: 140, rows: 50, seq: Some(7), ended: false }));
    answered_all(&window);
    assert!(ask(&window, |app, _| app.term_sync.refused() && !app.term_sync.attached_to("p2")));
    assert_eq!(painted(&window), "");
    push(&window, output("ana", "p2", 8, b"!"));
    host.snapshot(3, "p2", "new", 7);
    assert_eq!(host.resizes(2, WAIT).len(), 2);
    host.answer(false, 1, Ok(ResponseData::Ok));
    assert_eq!(painted(&window), "new!");
    window.close();
}

/// A new connection can deliver a snapshot from the middle of an update.
/// The pane keeps the old frame only for the same host, agent and PTY.
#[test]
fn a_refresh_reconnecting_in_a_redraw_keeps_only_this_runs_screen() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-reconnect", &["ana"]);
    hold_redraw(&window);
    show(&window, "ana");
    host.snapshot(0, "p1", "ready", 4);
    assert_eq!(host.resizes(1, WAIT).len(), 1);
    // Keep the first resize waiting until the next snapshot is on screen.
    // (Drawn before the connection goes: only what was on screen is kept.)
    assert_eq!(painted(&window), "ready");
    ask(&window, |app, cx| {
        app.term_sync.connected_again();
        app.sync_terminal_for_selected(cx);
    });
    host.snapshot(1, "p1", "\x1b[?2026h\x1b[?1049h\x1b[Hstage", 8);
    answered_all(&window);
    host.answer(false, 0, Ok(ResponseData::Ok));
    assert_eq!(host.resizes(2, WAIT).len(), 2);
    host.answer(false, 1, Ok(ResponseData::Ok));
    host.answer(false, 2, Ok(ResponseData::Ok));
    let until = Instant::now() + WAIT;
    while ask(&window, |app, _| app.resizing.is_some()) {
        assert!(Instant::now() < until, "the new grid never settled");
    }
    assert_eq!(host.resizes(2, WAIT).len(), 2, "the new snapshot sent the grid twice");
    assert_eq!(painted(&window), "ready");
    push(&window, output("ana", "p1", 9, b" one\x1b[?2026l"));
    assert_eq!(painted(&window), "stage one");
    push(&window, output("ana", "p1", 10, b"\x1b[?2026h\x1b[2J"));
    assert_eq!(painted(&window), "stage one");
    push(&window, output("ana", "p1", 11, b"\x1bc"));
    assert_eq!(painted(&window), "", "a real reset was hidden");
    push(&window, output("ana", "p1", 12, b"again"));
    assert_eq!(painted(&window), "again");
    ask(&window, |app, cx| {
        app.agents[0].agent_id = "another".into();
        app.sync_terminal_for_selected(cx);
    });
    assert_eq!(painted(&window), "");
    host.snapshot(2, "p2", "hello", 1);
    assert_eq!(host.resizes(3, WAIT).len(), 3);
    assert_eq!(painted(&window), "hello");

    // The same PTY ID does not authorize another viewer to see a frame.
    ask(&window, |app, cx| {
        let Some(ArmadaConn::LocalUnix { sock_path, user, wait, .. }) = app.conn.as_deref() else { unreachable!() };
        let mut other = user.clone();
        other.handle = "jo".into();
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path: sock_path.clone(), user: other, next_id: Arc::default(), wait: *wait }));
        app.term_sync.connected_again();
        app.sync_terminal_for_selected(cx);
    });
    assert_eq!(painted(&window), "");
    host.answer(true, 3, Err("forbidden"));
    answered_all(&window);
    assert_eq!(painted(&window), "");
    window.close();
}

/// Older hosts send ANSI and no sequence numbers. Once a numbered
/// snapshot arrives, stray legacy output must not enter the new run.
#[test]
fn a_refresh_from_an_older_host_keeps_ansi_but_never_mixes_the_streams() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-legacy", &["ana"]);
    let old = || ServerPush::PtyOutput { tree_id: "t".into(), handle: "ana".into(), bytes: b"!".to_vec(), pty_id: None, seq: None };
    show(&window, "ana");
    host.answer(true, 0, Err("snapshot_err"));
    answered_all(&window);
    assert!(ask(&window, |app, _| app.term_sync.refused()));
    push(&window, old());
    assert_eq!(host.attaches(2), 2);
    host.answer(true, 1, Ok(ResponseData::PtyAttached { pty_id: "p1".into(), snapshot: b"\x1b[32mhello".to_vec(), cols: 80, rows: 25, seq: None, ended: false }));
    answered_all(&window);
    push(&window, old());
    assert_eq!(painted(&window), "hello!");
    ask(&window, |app, cx| {
        app.term_sync.connected_again();
        app.sync_terminal_for_selected(cx);
    });
    host.snapshot(2, "p2", "ready", 1);
    answered_all(&window);
    push(&window, old());
    assert_eq!(painted(&window), "ready");
    push(&window, output("ana", "p2", 3, b"!"));
    host.answer(true, 3, Ok(ResponseData::PtyAttached { pty_id: "p1".into(), snapshot: b"old".to_vec(), cols: 80, rows: 25, seq: None, ended: false }));
    answered_all(&window);
    assert!(ask(&window, |app, _| app.term_sync.refused() && app.current_agent_ref().unwrap().pty_id.as_deref() == Some("p2")));
    assert_eq!(painted(&window), "ready");
    push(&window, output("ana", "p2", 4, b"?"));
    host.snapshot(4, "p2", "new", 2);
    answered_all(&window);
    assert_eq!(painted(&window), "new!?");
    window.close();
}

/// Permission can change while a window is open. Neither a held frame
/// nor messages queued behind the denial can bring that terminal back.
#[test]
fn a_refresh_denied_by_the_host_revokes_the_open_terminal() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-denied", &["ana"]);
    hold_redraw(&window);
    show(&window, "ana");
    host.snapshot(0, "p1", "ready", 1);
    assert_eq!(host.resizes(1, WAIT).len(), 1);
    host.answer(false, 0, Ok(ResponseData::Ok));
    push(&window, output("ana", "p1", 2, b"\x1b[?2026h\x1b[2J"));
    assert_eq!(painted(&window), "ready");
    show(&window, "ana");
    host.answer(true, 1, Err("forbidden"));
    answered_all(&window);
    assert_eq!(painted(&window), "", "the last complete frame survived loss of access");
    push(&window, output("ana", "p1", 3, b"hidden\x1b[?2026l"));
    ask(&window, |app, cx| {
        let (tx, rx) = mpsc::channel();
        app.pty_tx = tx;
        let asks = app.resize_asks;
        app.message(Msg::PtyBytes(b"queued".to_vec(), 1), cx);
        app.message(Msg::PtyResized(80, 24), cx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.resize_asks, asks);
        assert!(!app.shows_terminal("t", "ana", "p1"));
        assert!(!app.term_sync.attached_to("p1"));
        assert_eq!(app.term_sync.attachment(), 2);
        assert!(matches!(app.terminal.read(cx).lock(), crate::terminal_view::Lock::Ended { .. }));
    });
    assert_eq!(painted(&window), "");
    assert_eq!(copy(&window).0, "");
    show(&window, "ana");
    host.snapshot(2, "p1", "allowed again", 4);
    assert_eq!(copy_comes_to(&window, "allowed again"), "allowed again");
    window.close();
}

#[test]
fn a_blank_pane_waits_for_the_shells_paste_and_arrow_modes() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("blank-input", &["a", "b"]);
    hold_redraw(&window);
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, _| {
        app.pty_tx = tx;
        for a in &mut app.agents {
            a.cli = CliKind::Command;
            a.pty_id = Some(a.handle.clone());
        }
    });
    let key = |name: &'static str| {
        ask(&window, move |_, cx| cx.headless_key_event(olo_kit::KeyDownEvent {
            keystroke: olo_kit::Keystroke::parse(name).unwrap(), is_held: false,
        })).recv_timeout(WAIT).unwrap();
        ask(&window, |_, _| ());
    };
    for (k, handle) in ["a", "b"].into_iter().enumerate() {
        show(&window, handle);
        assert_eq!(host.attaches(k + 1), k + 1);
        ask(&window, |app, cx| app.terminal.update(cx, |t, cx| {
            t.take_keyboard(cx);
            t.paste_text("one\ntwo".into(), cx);
        }));
        key("enter");
        key("up");
        assert!(writer.try_recv().is_err(), "the shell has not answered yet");
        if k == 0 {
            host.snapshot(k, handle, "\x1b[?2004h\x1b[?1hReady", 1);
            let batch = writer.recv_timeout(WAIT).unwrap();
            assert_eq!(batch.pty_id.as_deref(), Some(handle));
            assert_eq!(batch.bytes, b"\x1b[200~one\ntwo\x1b[201~\r\x1bOA");
            ask(&window, |app, _| app.agents[0].pty_id = None);
            key("up");
            let arrow = writer.recv_timeout(WAIT).unwrap();
            assert_eq!(arrow.pty_id.as_deref(), Some(handle));
            assert_eq!(arrow.bytes, &batch.bytes[batch.bytes.len()-3..]);
        } else {
            host.answer(true, k, Ok(ResponseData::Ok));
            answered_all(&window);
            assert!(writer.try_recv().is_err(), "a failed attach sent input");
        }
    }
    window.close();
}

#[test]
fn late_output_cannot_attach_a_hidden_terminal() {
    let _lint = olo_kit::lint::Lint::new();
    for helm in [false, true] {
        let (window, mut host, _dir) = window("late-output", &["a"]);
        ask(&window, |app, _| {
            let mut status = crate::projects::test_host::status(true);
            status.helm_preview = olo_armada_proto::helm_preview::VERSION;
            app.status = Some(status);
        });
        show(&window, "a");
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "p1", "Ready", 1);
        assert_eq!(copy_comes_to(&window, "Ready"), "Ready");
        let before = ask(&window, move |app, cx| {
            if helm {
                assert!(app.command("helm", cx));
            } else {
                app.message(Msg::SelectTab(crate::MainTab::Board.index()), cx);
            }
            assert!(app.agent_in_front().is_none());
            (app.term_sync.attachment(), app.resizing)
        });
        push(&window, output("a", "p1", 2, b"late"));
        push(&window, ServerPush::PtyResized { tree_id: "t".into(), handle: "a".into(), pty_id: "p1".into(), seq: 3, cols: 80, rows: 24 });
        assert_eq!(ask(&window, |app, _| (app.term_sync.attachment(), app.resizing)), before);
        window.close();
    }
}

/// A program's last words can come after the news that it ended (the host tells its news
/// first where the link is behind), and they show the cursor again, as most programs do as
/// they end. The words are shown whole, a sequence and a letter cut between two of them
/// too, with no cursor that says the terminal can be typed in. The terminal's own end
/// says as much before its agent's news does; the agent's next run has its cursor.
#[test]
fn an_ended_agents_last_words_show_no_cursor() {
    let _lint = olo_kit::lint::Lint::new();
    for by_the_terminal in [false, true] {
        let (window, mut host, _dir) = window("last-words", &["a"]);
        show(&window, "a");
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "p1", "Ready", 1);
        assert_eq!(copy_comes_to(&window, "Ready"), "Ready");
        let cursor = |window: &WindowHandle<ArmadaApp>| ask(window, |app, cx| app.terminal.read(cx).draws_cursor());
        assert!(cursor(&window));
        let end = if by_the_terminal {
            ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: Some("p1".into()) }
        } else {
            ServerPush::AgentUpdated(agent("a", AgentState::Stopped))
        };
        push(&window, end);
        for (bytes, seq) in [&b"\x1b[?25h\x1b[2"[..], b"J\x1b[HCaf\xc3", b"\xa9 closed"].into_iter().zip(2..) {
            push(&window, output("a", "p1", seq, bytes));
            assert!(!cursor(&window), "by_the_terminal {by_the_terminal}: an ended terminal has a cursor to type at");
        }
        assert_eq!(copy(&window).0, "Café closed", "by_the_terminal {by_the_terminal}");

        let mut next = agent("a", AgentState::Working);
        next.pty_id = Some("p2".into());
        push(&window, ServerPush::AgentUpdated(next));
        assert_eq!(host.attaches(2), 2);
        host.snapshot(1, "p2", "Again", 1);
        assert_eq!(copy_comes_to(&window, "Again"), "Again");
        assert!(cursor(&window), "by_the_terminal {by_the_terminal}: the next run has no cursor");
        window.close();
    }
}

#[test]
fn an_agent_stopped_during_the_first_attach_says_so_in_its_pane() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("stopped-on-attach", &["a"]);
    show(&window, "a");
    assert_eq!(host.attaches(1), 1);
    let before = ask(&window, |app, _| app.toast.clone());
    // The host has already stopped the program. Its updated listing is still on the way.
    host.answer(true, 0, Err("no_live_pty"));
    answered_all(&window);
    assert_eq!(copy(&window).0, olo_kit::tr!("{} isn’t running. Start it to see its terminal.", "a"));
    assert_eq!(ask(&window, |app, _| app.toast.clone()), before);
    let mut next = agent("a", AgentState::Working);
    next.pty_id = Some("p2".into());
    push(&window, ServerPush::AgentUpdated(next));
    assert_eq!(host.attaches(2), 2);
    host.snapshot(1, "p2", "Ready", 1);
    assert_eq!(copy_comes_to(&window, "Ready"), "Ready");
    window.close();
}

/// An agent stopped while its app was behind on its terminal: what the app missed is gone
/// with the run, and its last whole screen stays, with no cursor and nothing sent to it.
/// Whether the stop is news by the time the app asks for what it missed or not, and whether
/// the project is listed anew before the host's answer or after it, the pane isn't told that
/// the agent isn't running, nor the person in red that it has no terminal. (A stopped agent
/// is listed with no run: that was taken for another one, and the screen emptied for it.)
#[test]
fn a_run_stopped_while_its_app_was_behind_keeps_its_last_screen() {
    let _lint = olo_kit::lint::Lint::new();
    for (known, listing) in [(true, ""), (false, ""), (true, "before"), (false, "before"), (true, "after"), (false, "after")] {
        let case = format!("known {known}, listed {listing}");
        let (window, mut host, _dir) = window("stopped-behind", &["a"]);
        show(&window, "a");
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "p1", "Ready", 1);
        assert_eq!(copy_comes_to(&window, "Ready"), "Ready");
        let before = ask(&window, |app, _| app.toast.clone());
        let stopped = || agent("a", AgentState::Stopped);
        if known {
            push(&window, ServerPush::AgentUpdated(stopped()));
        }
        push(&window, output("a", "p1", 2, b" steady"));
        push(&window, output("a", "p1", 9, b"never seen"));
        assert_eq!(host.attaches(2), 2, "a change missing asked nothing");
        if listing == "before" {
            listed(&window, stopped());
        }
        host.answer(true, 1, Err("no_live_pty"));
        answered_all(&window);
        if !known {
            push(&window, ServerPush::AgentUpdated(stopped()));
        }
        if listing == "after" {
            listed(&window, stopped());
        }
        push(&window, output("a", "p1", 10, b"late"));
        assert_eq!(copy(&window).0, "Ready steady", "{case}");
        assert_eq!(host.attaches_in(3, Duration::from_millis(100)), 2, "{case}: asked again for a run that is gone");
        let (after, cursor, gone) = ask(&window, |app, cx| (app.toast.clone(), app.terminal.read(cx).draws_cursor(), app.run_over("p1")));
        assert_eq!(after, before, "{case}");
        assert!(!cursor && gone, "{case}: the ended terminal looks as if it could be typed in");
        window.close();
    }
}

/// The last screen of an agent that has stopped stays in its unlocked pane, and nothing
/// typed or pasted there is sent: whether a listing or its news says so before the host says
/// that its terminal ended, or its app was behind and heard that there is no terminal, or the
/// terminal's end came first and so many others ended since that the window forgot this one.
/// What is typed reaches the agent's next run. (A listing names no run for a stopped agent:
/// the pane kept its screen, with no cursor, and still sent what was typed.)
#[test]
fn nothing_typed_at_a_stopped_agents_last_screen_is_sent() {
    let _lint = olo_kit::lint::Lint::new();
    for ends in ["listed", "told", "gone", "exited"] {
        let (window, mut host, _dir) = window("stopped-input", &["a"]);
        let shell = |state: AgentState, run: Option<&str>| {
            let mut a = agent("a", state);
            (a.cli, a.pty_id) = (CliKind::Command, run.map(str::to_owned));
            a
        };
        let exited = |pty: String| ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: Some(pty) };
        let (tx, writer) = mpsc::channel();
        let running = shell(AgentState::Working, Some("p1"));
        ask(&window, move |app, _| (app.pty_tx, app.agents[0]) = (tx, running));
        let types = || {
            ask(&window, |app, cx| {
                app.terminal.update(cx, |t, cx| {
                    t.take_keyboard(cx);
                    t.paste_text("one".into(), cx);
                })
            });
            ask(&window, |_, cx| cx.headless_key_event(olo_kit::KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held: false })).recv_timeout(WAIT).unwrap();
            ask(&window, |_, _| ());
        };
        let sent = |run: &str| {
            for bytes in [&b"one"[..], b"\r"] {
                let batch = writer.recv_timeout(WAIT).unwrap();
                assert_eq!((batch.pty_id.as_deref(), &batch.bytes[..]), (Some(run), bytes), "{ends}");
            }
        };
        show(&window, "a");
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "p1", "Ready", 1);
        assert_eq!(copy_comes_to(&window, "Ready"), "Ready");
        types();
        sent("p1");

        match ends {
            "listed" => listed(&window, shell(AgentState::Stopped, None)),
            "told" => push(&window, ServerPush::AgentUpdated(shell(AgentState::Stopped, None))),
            "gone" => {
                push(&window, output("a", "p1", 9, b"never seen"));
                assert_eq!(host.attaches(2), 2);
                host.answer(true, 1, Err("no_live_pty"));
                answered_all(&window);
            }
            _ => push(&window, exited("p1".into())),
        }
        if matches!(ends, "gone" | "exited") {
            for n in 0..crate::transfers::ENDED_KEPT {
                push(&window, exited(format!("other-{n}")));
            }
        }
        types();
        assert!(writer.try_recv().is_err(), "{ends}: what was typed at a stopped agent's last screen was sent");
        assert_eq!(copy(&window).0, "Ready", "{ends}");
        assert!(!ask(&window, |app, cx| app.terminal.read(cx).draws_cursor()), "{ends}: it has a cursor to type at");

        let asked = host.attaches(1);
        push(&window, ServerPush::AgentUpdated(shell(AgentState::Working, Some("p2"))));
        assert_eq!(host.attaches(asked + 1), asked + 1, "{ends}");
        host.snapshot(asked, "p2", "Again", 1);
        assert_eq!(copy_comes_to(&window, "Again"), "Again", "{ends}");
        types();
        sent("p2");
        window.close();
    }
}

/// An agent started again after a stop that left its last screen in the pane: that screen
/// goes, and the pane says how the agent stands and then shows its next run, whichever comes
/// first of its news and that run's output. (That run's first change had the last one count
/// as missed again: told that there was no terminal, the pane kept the old screen.)
#[test]
fn an_agent_started_again_after_a_gap_leaves_its_last_screen() {
    let _lint = olo_kit::lint::Lint::new();
    for news_first in [true, false] {
        let (window, mut host, _dir) = window("started-again", &["a"]);
        show(&window, "a");
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "p1", "Ready", 1);
        assert_eq!(copy_comes_to(&window, "Ready"), "Ready");
        push(&window, output("a", "p1", 9, b"never seen"));
        assert_eq!(host.attaches(2), 2);
        host.answer(true, 1, Err("no_live_pty"));
        answered_all(&window);
        push(&window, ServerPush::AgentUpdated(agent("a", AgentState::Stopped)));
        assert_eq!(copy(&window).0, "Ready");

        let expected = if news_first {
            let mut waits = agent("a", AgentState::Starting);
            let delay = olo_armada_proto::StartWait { at_ms: 0, why: "Codex is busy".into() };
            let message = olo_kit::tr!("{} starts at {}: {}.", "a", crate::start_wait_time(&delay), delay.why);
            waits.start_waits = Some(delay);
            push(&window, ServerPush::AgentUpdated(waits));
            message
        } else {
            push(&window, output("a", "p2", 1, b"Again"));
            olo_kit::tr!("{} isn’t running. Start it to see its terminal.", "a")
        };
        assert_eq!(host.attaches(3), 3, "news_first {news_first}: the next run was never asked for");
        host.answer(true, 2, Err("no_live_pty"));
        answered_all(&window);
        assert_eq!(copy(&window).0, expected, "news_first {news_first}");

        let mut next = agent("a", AgentState::Working);
        next.pty_id = Some("p2".into());
        push(&window, ServerPush::AgentUpdated(next));
        assert_eq!(host.attaches(4), 4);
        host.snapshot(3, "p2", "Again", 1);
        assert_eq!(copy_comes_to(&window, "Again"), "Again", "news_first {news_first}");
        window.close();
    }
}

/// What is typed while an agent's terminal is coming is held across an attach asked again
/// by itself (a change missing from the snapshot) and reaches the same run in order once the
/// snapshot is in; nothing typed before a failed attach reaches it. (Asked again for a gap,
/// what was typed before the first answer was let go.)
#[test]
fn input_held_across_a_retry_reaches_the_same_run_and_none_crosses_a_failed_attach() {
    let _lint = olo_kit::lint::Lint::new();
    for (gap, early, fail_again) in [(false, false, false), (true, false, false), (false, false, true), (false, true, false)] {
        let (window, mut host, _dir) = window("input-retry", &["a"]);
        hold_redraw(&window);
        let (tx, writer) = mpsc::channel();
        ask(&window, move |app, _| {
            app.pty_tx = tx;
            app.agents[0].cli = CliKind::Command;
            app.agents[0].pty_id = Some("p1".into());
        });
        show(&window, "a");
        assert_eq!(host.attaches(1), 1);
        let paste = |text: &'static str| ask(&window, move |app, cx| app.terminal.update(cx, |t, cx| {
            t.take_keyboard(cx);
            t.paste_text(text.into(), cx);
        }));
        paste("first");
        if gap {
            push(&window, output("a", "p1", 3, b"gap"));
            host.snapshot(0, "p1", "stale", 1);
            assert_eq!(copy_comes_to(&window, "stale"), "stale");
        } else if early {
            // A prompt that arrives before the refusal wakes the retry.
            // The paste held for the failed attempt must stay discarded.
            push(&window, output("a", "p1", 3, b"prompt"));
            host.answer(true, 0, Err("snapshot_err"));
        } else {
            host.answer(true, 0, Err("snapshot_err"));
            answered_all(&window);
            paste("between");
            push(&window, output("a", "p1", 3, b"retry"));
        }
        assert_eq!(host.attaches(2), 2);
        paste("one\ntwo");
        ask(&window, |_, cx| cx.headless_key_event(olo_kit::KeyDownEvent {
            keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held: false,
        })).recv_timeout(WAIT).unwrap();
        ask(&window, |_, _| ());
        assert!(writer.try_recv().is_err());
        if fail_again {
            host.answer(true, 1, Err("snapshot_err"));
            answered_all(&window);
            paste("after");
        } else {
            host.snapshot(1, "p1", "\x1b[?2004hReady", 3);
            let sent: &[u8] = if gap { b"\x1b[200~first\x1b[201~\x1b[200~one\ntwo\x1b[201~\r" } else { b"\x1b[200~one\ntwo\x1b[201~\r" };
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, sent, "gap: {gap}");
        }
        assert!(writer.try_recv().is_err());
        window.close();
    }
}

#[test]
fn a_notice_without_a_pty_cannot_send_a_paste_or_resize_by_handle() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("notice-input", &["a"]);
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, _| {
        app.pty_tx = tx;
        let a = &mut app.agents[0];
        a.cli = CliKind::Command;
        a.pty_id = None;
        a.state = AgentState::Stopped;
    });
    show(&window, "a");
    assert_eq!(host.attaches(1), 1);
    host.answer(true, 0, Err("no_pty"));
    answered_all(&window);
    assert!(!copy(&window).0.is_empty());
    ask(&window, |app, cx| {
        app.terminal.update(cx, |t, cx| {
            t.set_lock(crate::terminal_view::Lock::Open, cx);
            t.paste_text("one\ntwo".into(), cx);
        });
    });
    let before = copy(&window).1;
    ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(980.0), px(620.0))));
    olo_kit::lint::settle(&window);
    assert_ne!(copy(&window).1, before);
    assert_eq!(ask(&window, |app, _| app.resize_asks), 0);
    assert!(writer.try_recv().is_err());
    window.close();
}


mod clipboard {
    use super::*;
    use crate::transfers::Clipboard;
    use olo_kit::TextInput;

    type Window = WindowHandle<ArmadaApp>;

    fn start(w: &Window) -> mpsc::Receiver<crate::PtyWrite> {
        let (tx, writer) = mpsc::channel();
        ask(w, move |app, _| {
            app.pty_tx = tx;
            for a in &mut app.agents {
                a.cli = CliKind::Command;
                a.has_pty = true;
                a.pty_id = Some(a.handle.clone());
            }
        });
        hold_redraw(w);
        show(w, "a");
        writer
    }

    fn read(w: &Window) -> impl FnOnce(Clipboard) {
        ask(w, |app, cx| app.terminal.update(cx, |t, cx| t.text_reply(cx)))
    }

    fn text(w: &Window, s: &'static str) {
        ask(w, move |app, cx| app.terminal.update(cx, |t, cx| t.insert_text(s, cx)));
    }

    fn enter(w: &Window) { press(w, "enter"); }

    fn press(w: &Window, key: &'static str) {
        ask(w, move |app, cx| {
            app.terminal.update(cx, |t, cx| t.take_keyboard(cx));
            cx.headless_key_event(olo_kit::KeyDownEvent {
                keystroke: olo_kit::Keystroke::parse(key).unwrap(), is_held: false,
            })
        }).recv_timeout(WAIT).unwrap();
        ask(w, |_, _| ());
    }

    fn held_codex_line(parts: &[&'static str]) -> Vec<u8> {
        let (w, mut host, _dir) = window("codex-return", &["a"]);
        let (tx, writer) = mpsc::channel();
        ask(&w, move |app, _| {
            app.pty_tx = tx;
            app.agents[0].cli = CliKind::Codex;
            app.agents[0].has_pty = true;
            app.agents[0].pty_id = Some("p1".into());
            let key = app.agent_key("t", "a");
            app.unlocked_terminals.insert(key);
        });
        hold_redraw(&w);
        show(&w, "a");
        assert_eq!(host.attaches(1), 1);
        for &part in parts {
            text(&w, part);
        }
        enter(&w);
        assert!(writer.try_recv().is_err());
        let line = "─".repeat(140);
        host.snapshot(0, "p1", &format!("\x1b[?2004h{line}\r\n› Ask Codex to do anything\r\n{line}\r\n  GPT-5.5 default · ~/review\r\n  ← for agents · ? for shortcuts"), 1);
        let write = writer.recv_timeout(WAIT).unwrap();
        assert_eq!(write.keys.len(), 1);
        assert_eq!(write.keys[0].key, "enter");
        assert_eq!(write.keys[0].at as usize + 1, write.bytes.len());
        w.close();
        write.bytes
    }

    /// A burst without paste markers leaves Return in the Codex draft.
    #[test]
    fn a_line_typed_before_attach_still_submits_at_the_empty_codex_prompt() {
        let _lint = olo_kit::lint::Lint::new();
        assert_eq!(held_codex_line(&["Say ", "one plum."]), b"\x1b[200~Say one plum.\x1b[201~\r");
        for word in ["continue", "続けて"] {
            assert_eq!(held_codex_line(&[word]), format!("\x1b[200~{word}\x1b[201~\r").into_bytes());
        }
    }

    #[test]
    fn codex_shortcuts_stay_keys_when_the_terminal_arrives() {
        let _lint = olo_kit::lint::Lint::new();
        for input in ["?", "?one plum", "/", "!", "@", "$"] {
            assert_eq!(held_codex_line(&[input]), format!("{input}\r").into_bytes());
        }
    }

    fn switched(live: bool, retry: bool) {
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("stale-paste", &["a", "b"]);
        let writer = start(&w);
        assert_eq!(host.attaches(1), 1);
        let reply = read(&w);
        let oversized = read(&w);
        if retry {
            host.answer(true, 0, Err("snapshot_err"));
            answered_all(&w);
            push(&w, output("a", "a", 2, b"again"));
        } else {
            show(&w, "b");
        }
        assert_eq!(host.attaches(2), 2);
        let id = if retry { "a" } else { "b" };
        if live {
            host.snapshot(1, id, "ready", 2);
            answered_all(&w);
        }
        let current = read(&w);
        reply(Clipboard::Text("wrong".into()));
        text(&w, "right");
        oversized(Clipboard::TextTooLarge);
        current(Clipboard::Nothing);
        if !live {
            host.snapshot(1, id, "ready", 2);
            answered_all(&w);
        }
        let write = writer.recv_timeout(WAIT).unwrap();
        assert_eq!(write.pty_id.as_deref(), Some(id));
        assert_eq!(write.bytes, b"right");
        assert!(writer.try_recv().is_err());
        w.close();
    }

    #[test]
    fn a_late_paste_cannot_join_another_agents_hold() { switched(false, false); }

    #[test]
    fn a_late_paste_cannot_reach_another_live_agent() { switched(true, false); }

    #[test]
    fn a_late_paste_cannot_cross_a_failed_attach() { switched(false, true); }

    #[test]
    fn a_paste_during_a_host_switch_cannot_reach_the_unseen_terminal() {
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut first, dir) = window("host-paste", &["a"]);
        let mut one = crate::heard_while_listed::local("one", &dir.join("d.sock"));
        let sock_path = dir.join("second.sock");
        let mut second = PtyHost::new(&sock_path);
        let mut two = crate::heard_while_listed::local("two", &sock_path);
        one.label = "Studio".into();
        two.label = one.label.clone();
        ask(&w, move |app, _| {
            app.config.active_host_id = Some(one.id.clone());
            app.connected_host_id = Some(one.id.clone());
            app.connected_host = Some(one);
        });
        let writer = start(&w);
        assert_eq!(first.attaches(1), 1);
        first.snapshot(0, "a", "first", 1);
        answered_all(&w);
        assert_eq!(painted(&w), "first");
        let old = read(&w);
        // Both hosts list the same project, handle, agent ID and PTY ID.
        let during = ask(&w, move |app, cx| {
            let agents = app.agents.clone();
            let user = app.conn.as_ref().unwrap().user().clone();
            assert!(app.select_host(&two.id, cx));
            app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
            app.connected_host_id = Some(two.id.clone());
            app.connected_host = Some(two);
            app.active_tree = Some("t".into());
            app.agents = agents;
            app.selected_agent = Some("a".into());
            app.sync_terminal_for_selected(cx);
            app.terminal.update(cx, |t, cx| t.text_reply(cx))
        });
        assert_eq!(second.attaches(1), 1);
        let slow = read(&w);
        during(Clipboard::Text("before the screen".into()));
        enter(&w);
        second.snapshot(0, "a", "second", 1);
        answered_all(&w);
        assert_eq!(painted(&w), "second");
        old(Clipboard::Text("old".into()));
        slow(Clipboard::Text("late".into()));
        read(&w)(Clipboard::Text("visible".into()));
        let sent = writer.recv_timeout(WAIT).unwrap();
        assert_eq!(sent.bytes, b"visible");
        assert_eq!(sent.host, ask(&w, |app, _| app.input_host()));
        assert!(writer.try_recv().is_err());
        w.close();
    }

    #[test]
    fn a_late_file_offer_cannot_upload_to_another_host() {
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut first, dir) = window("file-paste", &["a", "b"]);
        let _writer = start(&w);
        assert_eq!(first.attaches(1), 1);
        let reply = ask(&w, |app, cx| {
            let ticket = app.terminal.update(cx, |t, cx| t.reserve_paste(cx));
            app.file_reply(ticket, cx).unwrap()
        });
        let sock = dir.join("second.sock");
        let mut second = PtyHost::new(&sock);
        ask(&w, move |app, _| {
            let user = app.conn.as_ref().unwrap().user().clone();
            app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
            app.connected_host = Some(serde_json::from_value(serde_json::json!({"id":"two","label":"Two","address":"local"})).unwrap());
            let mut status = crate::projects::test_host::status(true);
            status.files = true;
            app.status = Some(status);
        });
        show(&w, "b");
        assert_eq!(second.attaches(1), 1);
        reply(crate::transfers::Clipboard::Picture { mime: "image/png".into(), bytes: vec![1, 2, 3] });
        assert!(!ask(&w, |app, _| app.upload.is_some()));
        assert!(second.uploads.try_recv().is_err() && first.uploads.try_recv().is_err());
        let current = ask(&w, |app, cx| {
            let ticket = app.terminal.update(cx, |t, cx| t.reserve_paste(cx));
            app.file_reply(ticket, cx).unwrap()
        });
        current(crate::transfers::Clipboard::Picture { mime: "image/png".into(), bytes: vec![4, 5] });
        let (line, _) = second.uploads.recv_timeout(WAIT).unwrap();
        let (_, header) = line.split_once(' ').unwrap();
        let header: olo_armada_proto::files::FileHeader = serde_json::from_str(header).unwrap();
        assert!(matches!(header.ask, olo_armada_proto::files::FileAsk::Put { handle, size: 2, .. } if handle == "b"));
        w.close();
    }

    #[test]
    fn return_waits_for_paste_before_and_after_a_snapshot() {
        let _lint = olo_kit::lint::Lint::new();
        for live in [false, true] {
            let (w, mut host, _dir) = window("paste-order", &["a"]);
            let writer = start(&w);
            assert_eq!(host.attaches(1), 1);
            text(&w, "echo ");
            let first = read(&w);
            enter(&w);
            let second = read(&w);
            if live {
                host.snapshot(0, "a", "ready", 1);
                answered_all(&w);
            }
            second(Clipboard::Text("two".into()));
            first(Clipboard::Text("one".into()));
            ask(&w, |_, _| ());
            if !live {
                host.snapshot(0, "a", "ready", 1);
                answered_all(&w);
            }
            let bytes: Vec<_> = writer.try_iter().flat_map(|w| w.bytes).collect();
            assert_eq!(bytes, b"echo one\rtwo");
            let empty = read(&w);
            text(&w, "next");
            assert!(writer.try_recv().is_err());
            empty(Clipboard::Nothing);
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"next");
            w.close();
        }
    }

    #[test]
    fn an_older_host_refuses_the_paste_and_names_the_update_command() {
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("old-paste", &["a"]);
        let writer = start(&w);
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "a", "ready", 1);
        answered_all(&w);
        let reply = ask(&w, |app, cx| {
            let mut status = crate::projects::test_host::status(true);
            status.files = false;
            app.status = Some(status);
            let ticket = app.terminal.update(cx, |t, cx| t.reserve_paste(cx));
            app.file_reply(ticket, cx).unwrap()
        });
        reply(Clipboard::Picture { mime: "image/png".into(), bytes: vec![4, 5] });
        let (message, failed) = ask(&w, |app, _| app.toast.clone()).expect("the file was refused");
        let menu = olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"]);
        assert!(failed && message.contains(&menu), "{message}");
        assert!(host.uploads.try_recv().is_err() && writer.try_recv().is_err());
        w.close();
    }

    #[test]
    fn return_waits_for_the_uploaded_path_and_is_discarded_on_failure() {
        use olo_armada_proto::files::FileAnswer;
        use std::io::{Read as _, Write as _};
        let _lint = olo_kit::lint::Lint::new();
        for succeeds in [true, false] {
            let (w, mut host, _dir) = window("upload-order", &["a"]);
            let writer = start(&w);
            assert_eq!(host.attaches(1), 1);
            host.snapshot(0, "a", "ready", 1);
            answered_all(&w);
            let reply = ask(&w, |app, cx| {
                let mut status = crate::projects::test_host::status(true);
                status.files = true;
                app.status = Some(status);
                let ticket = app.terminal.update(cx, |t, cx| t.reserve_paste(cx));
                app.file_reply(ticket, cx).unwrap()
            });
            text(&w, "tail");
            reply(crate::transfers::Clipboard::Picture { mime: "image/png".into(), bytes: vec![4, 5] });
            let (_, mut put) = host.uploads.recv_timeout(WAIT).unwrap();
            put.set_read_timeout(Some(WAIT)).unwrap();
            // A transfer can take longer than the clipboard read timeout.
            ask(&w, |app, cx| app.terminal.update(cx, |t, _| *t.redraw_time.as_mut().unwrap() += Duration::from_secs(3)));
            enter(&w);
            assert!(writer.try_recv().is_err(), "input reached the shell before the file");
            let answer = if succeeds {
                writeln!(put, "{}", serde_json::to_string(&FileAnswer::go_on()).unwrap()).unwrap();
                let mut bytes = [0; 2];
                put.read_exact(&mut bytes).unwrap();
                assert_eq!(bytes, [4, 5]);
                FileAnswer { path: Some("/a/picture.png".into()), ..FileAnswer::go_on() }
            } else {
                FileAnswer::refused("full", "no space")
            };
            writeln!(put, "{}", serde_json::to_string(&answer).unwrap()).unwrap();
            let until = Instant::now() + WAIT;
            while ask(&w, |app, _| app.upload.is_some()) {
                assert!(Instant::now() < until, "the host answered but the upload did not finish");
            }
            text(&w, "next");
            let bytes: Vec<_> = writer.try_iter().flat_map(|w| w.bytes).collect();
            assert_eq!(bytes, if succeeds { b"/a/picture.png tail\rnext".as_slice() } else { b"next" });
            w.close();
        }
    }

    #[test]
    fn an_expired_paste_drops_the_waiting_line() {
        let _lint = olo_kit::lint::Lint::new();
        let mut deliveries = Vec::new();
        for (empty, install_ms) in [(false, 3000), (true, 3000), (false, 2050), (true, 2050)] {
            let (w, mut host, _dir) = window("paste-handoff", &["a"]);
            let writer = start(&w);
            assert_eq!(host.attaches(1), 1);
            let advance = |ms| ask(&w, move |app, cx| app.terminal.update(cx, |t, _| *t.redraw_time.as_mut().unwrap() += Duration::from_millis(ms)));
            let reply = read(&w);
            advance(100);
            if empty { text(&w, "x"); } else { enter(&w); }
            advance(1700);
            reply(if empty { Clipboard::Nothing } else { Clipboard::Text("echo one".into()) });
            advance(install_ms - 1800);
            host.snapshot(0, "a", "ready", 1);
            answered_all(&w);
            text(&w, "z");
            deliveries.push(writer.try_iter().flat_map(|w| w.bytes).collect::<Vec<_>>());
            w.close();
        }
        assert_eq!(deliveries, [b"z".as_slice(), b"z", b"z", b"xz"]);
        let (w, mut host, _dir) = window("paste-expiry", &["a"]);
        let writer = start(&w);
        assert_eq!(host.attaches(1), 1);
        text(&w, "echo ");
        let reply = read(&w);
        enter(&w);
        ask(&w, |app, cx| app.terminal.update(cx, |t, _| *t.redraw_time.as_mut().unwrap() += Duration::from_secs(3)));
        reply(Clipboard::Text("one".into()));
        ask(&w, |_, _| ());
        host.snapshot(0, "a", "ready", 1);
        answered_all(&w);
        text(&w, "z");
        assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"z");
        let huge = read(&w);
        enter(&w);
        huge(Clipboard::Text("x".repeat(65537)));
        text(&w, "k");
        assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"k");
        assert!(writer.try_recv().is_err());

        let oversized_offer = ask(&w, |app, cx| {
            let ticket = app.terminal.update(cx, |t, cx| t.reserve_paste(cx));
            app.file_reply(ticket, cx).unwrap()
        });
        enter(&w);
        oversized_offer(crate::transfers::Clipboard::TextTooLarge);
        text(&w, "j");
        assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"j");
        assert!(writer.try_recv().is_err());
        w.close();
    }

    #[test]
    fn only_a_live_run_reports_typing_lost_while_connecting() {
        const HANDLE: &str = "building-the-terminal-input-check";
        let _lint = olo_kit::lint::Lint::new();
        for (millis, size, same) in [(1999, 2, true), (2000, 2, true), (0, 65537, true), (3000, 2, false)] {
            let (w, mut host, _dir) = window("held-limit", &[HANDLE]);
            hold_redraw(&w);
            let (tx, writer) = mpsc::channel();
            ask(&w, move |app, cx| {
                app.pty_tx = tx;
                app.agents[0].cli = CliKind::Command;
                app.agents[0].has_pty = true;
                app.agents[0].pty_id = Some("old".into());
                cx.set_headless_scale(2.);
                cx.resize_window(olo_kit::size(px(crate::MIN_WIDTH), px(600.)));
            });
            show(&w, HANDLE);
            assert_eq!(host.attaches(1), 1);
            ask(&w, move |app, cx| {
                app.terminal.update(cx, |t, cx| {
                    t.insert_text(&"x".repeat(size), cx);
                    *t.redraw_time.as_mut().unwrap() += Duration::from_millis(millis);
                })
            });
            host.snapshot(0, if same { "old" } else { "new" }, "ready", 1);
            answered_all(&w);
            let sent = same && millis < 2000 && size < 65537;
            assert_eq!(writer.try_recv().ok().map(|w| w.bytes), sent.then(|| vec![b'x'; size]));
            text(&w, "next");
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"next");
            let said = ask(&w, |app, _| app.toast.clone().zip(app.toast_timer.as_ref().map(|(_, stay)| *stay)));
            let expected = (same && !sent).then(|| ((olo_kit::tr!("Nothing typed: {}’s terminal was still connecting. Type it again.", HANDLE), true), crate::FAILED_FOR));
            assert_eq!(said, expected, "{size} bytes, {millis} ms, same run {same}");
            w.close();
        }
    }

    #[test]
    fn paste_brackets_that_overflow_the_hold_discard_the_pending_suffix() {
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("bracket-limit", &["a"]);
        let writer = start(&w);
        assert_eq!(host.attaches(1), 1);
        read(&w)(Clipboard::Text(format!("echo {}", "x".repeat(65_520))));
        let suffix = read(&w);
        enter(&w);
        host.snapshot(0, "a", "\x1b[?2004h", 1);
        answered_all(&w);
        suffix(Clipboard::Text("date".into()));
        ask(&w, |_, _| ());
        assert!(writer.try_recv().is_err());
        text(&w, "z");
        assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"z");
        assert_eq!(ask(&w, |app, _| app.toast.clone()), Some((olo_kit::tr!("Nothing typed: {}’s terminal was still connecting. Type it again.", "a"), true)));
        w.close();
    }

    /// A wheel turn waiting behind a paste is a gesture on what was shown as it turned: its
    /// arrows go, in the cursor keys' mode then, only where the wheel, with the Shift it was
    /// turned with, would still be arrows when its turn comes; a key pressed after it goes
    /// whatever the screen. (The editor gone, its arrows recalled a command at the shell,
    /// and a Return behind them would have run it.)
    #[test]
    fn alternate_screen_wheel_and_up_wait_for_the_paste() {
        let _lint = olo_kit::lint::Lint::new();
        for (then, shift, wheel) in [
            ("\x1b[?1h", false, Some(b"\x1bOA".as_slice())),
            ("\x1b[?1049l", false, None),
            ("\x1b[?1007l", false, None),
            ("\x1b[?1000h", false, None),
            ("\x1b[?1000h", true, Some(b"\x1b[A".as_slice())),
        ] {
            let (w, mut host, _dir) = window("paste-wheel", &["a"]);
            let writer = start(&w);
            assert_eq!(host.attaches(1), 1);
            host.snapshot(0, "a", "\x1b[?1049h\x1b[?1007h", 1);
            answered_all(&w);
            let reply = read(&w);
            let term = olo_kit::lint::nodes(&w).into_iter().find(|n| n.role == "Terminal").unwrap();
            let at = point(px(term.x + term.width / 2.0), px(term.y + term.height / 2.0));
            ask(&w, move |app, cx| {
                let (_, height) = app.terminal.read(cx).row_grid(cx.scale_factor());
                let modifiers = olo_kit::Modifiers { shift, ..Default::default() };
                let turn = olo_kit::ScrollWheelEvent { position: at, delta: olo_kit::ScrollDelta::Pixels(point(px(0.0), px(height * 1.1))), modifiers, ..Default::default() };
                app.terminal.update(cx, |t, cx| t.wheel(&turn, cx));
            });
            press(&w, "up");
            assert!(writer.try_recv().is_err());
            push(&w, output("a", "a", 2, then.as_bytes()));
            reply(Clipboard::Text("one".into()));
            ask(&w, |_, _| ());
            let sent: Vec<_> = writer.try_iter().collect();
            let up = if then == "\x1b[?1h" { b"\x1bOA".as_slice() } else { b"\x1b[A" };
            let want: Vec<&[u8]> = [b"one".as_slice()].into_iter().chain(wheel).chain([up]).collect();
            assert_eq!(sent.iter().map(|w| w.bytes.as_slice()).collect::<Vec<_>>(), want, "{then:?}, shift {shift}");
            if wheel.is_some() {
                assert!(!sent[1].typed && sent[1].keys.is_empty(), "the wheel's arrows were sent as typed keys");
            }
            w.close();
        }
    }

    #[test]
    fn only_live_typing_gets_prediction_receipts() {
        use crate::TypingTold;
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("paste-echo", &["a"]);
        let writes = start(&w);
        let (tell, receipts) = mpsc::channel();
        let writer = ask(&w, move |app, _| {
            app.typing_through_conn();
            crate::pty_writer(app.typing_conn.clone(), move |ev| { let _ = tell.send(ev); })
        });
        assert_eq!(host.attaches(1), 1);
        text(&w, "held");
        host.snapshot(0, "a", "ready", 1);
        answered_all(&w);
        for (i, bytes) in [b"held".as_slice(), b"x"].into_iter().enumerate() {
            if i == 1 { text(&w, "x"); }
            writer.send(writes.recv_timeout(WAIT).unwrap()).unwrap();
            let seen = host.seen_until(WAIT, |rs| rs.iter().filter(|r| matches!(r, Request::PtyInput { .. })).count() > i);
            if i == 0 { assert!(receipts.try_recv().is_err(), "the held batch was never predicted"); }
            assert!(seen.iter().any(|r| matches!(r, Request::PtyInput { typed: true, bytes: sent, .. } if sent == bytes)));
        }
        assert!(matches!(receipts.recv_timeout(WAIT), Ok(TypingTold::Went(_, _, _, 1))));
        assert!(matches!(receipts.recv_timeout(WAIT), Ok(TypingTold::Answered(_, _, _, 1))));
        assert!(receipts.try_recv().is_err());
        w.close();
    }

    /// Paths that weren't typed are said, and stay as long as a failure does: they are read
    /// in the line's tip, which takes a moment to reach. (At a plain toast's 6 seconds they
    /// went before a person could rest the pointer on them.)
    #[test]
    fn uploaded_paths_belong_to_the_run_and_never_wait_in_an_input_queue() {
        use crate::transfers::{Dest, FilesMsg, Target, Uploaded};
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("paths", &["a", "b"]);
        let writer = start(&w);
        let uploaded = |partial, stopped, other_host, tree: &'static str, paths: Vec<String>| {
            ask(&w, move |app, cx| {
                let host = if other_host { "previous".to_owned() } else { app.host_key() };
                let target = Target { host, tree_id: tree.into(), handle: "a".into(), agent_id: None, pty_id: Some("a".into()), into: Dest::Terminal };
                let mut result = Uploaded::default();
                result.stopped = stopped;
                if stopped {
                    result.left = paths;
                } else {
                    result.paths = paths;
                }
                if partial {
                    result.failed = Some("second.png.".into());
                }
                app.toast = None;
                let ticket = app.terminal.update(cx, |t, cx| {
                    let ticket = t.reserve_paste(cx);
                    t.uploading(ticket);
                    ticket
                });
                app.message(Msg::Files(FilesMsg::Done(ticket, target, result)), cx);
                app.toast.clone()
            })
        };
        let done = |partial, stopped| uploaded(partial, stopped, false, "t", vec!["/a/picture.png".into()]);
        assert_eq!(host.attaches(1), 1);
        let (pending, error) = done(false, false).unwrap();
        assert!(!error && pending.contains("/a/picture.png"));
        let stay = || ask(&w, |app, _| app.toast_timer.as_ref().map(|(_, stay)| *stay));
        assert_eq!(stay(), Some(crate::FAILED_FOR));
        host.snapshot(0, "a", "ready", 1);
        answered_all(&w);
        assert!(writer.try_recv().is_err());

        let reply = read(&w);
        assert_eq!(done(false, false), Some((pending, false)));
        ask(&w, |app, cx| app.terminal.update(cx, |t, _| *t.redraw_time.as_mut().unwrap() += Duration::from_secs(3)));
        reply(Clipboard::Text("late".into()));
        ask(&w, |_, _| ());
        assert!(writer.try_recv().is_err());

        show(&w, "b");
        let (partial, error) = done(true, false).unwrap();
        assert!(error && partial.starts_with("second.png.") && partial.contains("/a/picture.png"));
        assert_eq!(stay(), Some(crate::FAILED_FOR));
        let (stopped, error) = done(false, true).unwrap();
        let menu = olo_kit::words::menu_path(&["Agent", "Remove Pasted Files…"]);
        assert!(!error && stopped.contains(&menu), "{stopped}");
        assert_eq!(stay(), Some(crate::SAID_FOR));
        assert_eq!(host.attaches(2), 2);
        host.snapshot(1, "b", "other", 1);
        answered_all(&w);
        // An upload can finish after the person switches agents.
        // Its full list must still be readable after the toast expires.
        let outer = ask(&w, |_, cx| cx.window_id());
        let paths: Vec<_> = (1..=4).map(|i| format!("/a/upload-21141/{}picture-{i}.png", "release/".repeat(18))).collect();
        for (other, tree, details) in [(true, "t", false), (false, "elsewhere", false), (false, "t", true)] {
            let _ = uploaded(false, false, other, tree, paths.clone());
            ask(&w, |app, cx| {
                app.toast = None;
                cx.invalidate();
            });
            let windows = olo_kit::ask_windows(WAIT, move |cx| {
                if cx.window_id() == outer {
                    return None;
                }
                let words = olo_kit::agent::tree(cx).nodes.into_iter().filter_map(|n| n.name).collect::<Vec<_>>();
                if !words.iter().any(|s| s.contains("/a/upload-21141/")) {
                    return None;
                }
                cx.close_window();
                Some(words)
            });
            assert_eq!(windows.len(), usize::from(details), "wrong upload details for {tree}, other host {other}");
            if details {
                let lines = &windows[0];
                assert!(paths.iter().all(|path| lines.iter().any(|s| s.contains(path.as_str()))), "{lines:?}");
                assert!(lines.iter().any(|s| s == olo_kit::words::tr("OK")));
            }
        }
        assert!(writer.try_recv().is_err());
        show(&w, "a");
        assert_eq!(host.attaches(3), 3);
        host.snapshot(2, "a", "back", 2);
        answered_all(&w);
        assert!(done(false, false).is_none());
        let path = writer.recv_timeout(WAIT).unwrap();
        assert_eq!(path.pty_id.as_deref(), Some("a"));
        assert_eq!(path.bytes, b"/a/picture.png ");
        assert!(writer.try_recv().is_err());
        w.close();
    }

    #[test]
    fn an_exit_with_the_same_pty_stops_a_put_or_its_path() {
        use olo_armada_proto::files::FileAnswer;
        use std::io::{Read as _, Write as _};
        let _lint = olo_kit::lint::Lint::new();
        // (Its end told by the agent's news, or by its terminal's end, with news of it read
        // before the end coming after it and still saying it runs.)
        for (in_flight, named) in [(true, false), (false, false), (true, true), (false, true)] {
            let (w, mut host, _dir) = window("paste-exit", &["a"]);
            let writer = start(&w);
            assert_eq!(host.attaches(1), 1);
            host.snapshot(0, "a", "ready", 1);
            answered_all(&w);
            let reply = ask(&w, |app, cx| {
                let mut status = crate::projects::test_host::status(true);
                status.files = true;
                app.status = Some(status);
                let ticket = app.terminal.update(cx, |t, cx| t.reserve_paste(cx));
                app.file_reply(ticket, cx).unwrap()
            });
            let exit = || {
                let mut a = ask(&w, |app, _| app.agents[0].clone());
                if named {
                    push(&w, ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: Some("a".into()) });
                } else {
                    a.state = AgentState::Exited { code: 0 };
                }
                push(&w, ServerPush::AgentUpdated(a));
            };
            if !in_flight { exit(); }
            reply(crate::transfers::Clipboard::Picture { mime: "image/png".into(), bytes: vec![4, 5] });
            if in_flight {
                let (_, mut put) = host.uploads.recv_timeout(WAIT).unwrap();
                put.set_read_timeout(Some(WAIT)).unwrap();
                writeln!(put, "{}", serde_json::to_string(&FileAnswer::go_on()).unwrap()).unwrap();
                let mut bytes = [0; 2];
                put.read_exact(&mut bytes).unwrap();
                assert_eq!(bytes, [4, 5]);
                exit();
                let saved = FileAnswer { path: Some("/a/picture.png".into()), ..FileAnswer::go_on() };
                writeln!(put, "{}", serde_json::to_string(&saved).unwrap()).unwrap();
                let until = Instant::now() + WAIT;
                while ask(&w, |app, _| app.upload.is_some()) {
                    assert!(Instant::now() < until, "upload did not finish");
                    std::thread::sleep(Duration::from_millis(10));
                }
                let ended = olo_kit::tr!("Uploaded, nothing typed: that terminal ended. In {}’s folder: {}", "a", "/a/picture.png");
                assert_eq!(ask(&w, |app, _| app.toast.clone()), Some((ended, false)), "named {named}");
            } else {
                assert!(!ask(&w, |app, _| app.upload.is_some()));
                assert!(host.uploads.try_recv().is_err());
            }
            assert!(writer.try_recv().is_err());
            w.close();
        }
    }

    /// A terminal the host said has ended takes no paths, whatever is read of its agent
    /// after (a listing from before the end, an attach that doesn't say it ended) and
    /// across a reconnect; the agent's next run, under the same name, takes them, also
    /// once an older host's end of a terminal it doesn't name comes after it is attached.
    #[test]
    fn an_ended_terminal_takes_no_paths_but_the_next_run_does() {
        use crate::transfers::{Dest, FilesMsg, Target, Uploaded};
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("pty-ended", &["a"]);
        let writer = start(&w);
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "a", "ready", 1);
        answered_all(&w);
        let done = |pty: &'static str| {
            ask(&w, move |app, cx| {
                let target = Target { host: app.host_key(), tree_id: "t".into(), handle: "a".into(), agent_id: None, pty_id: Some(pty.into()), into: Dest::Terminal };
                let mut result = Uploaded::default();
                result.paths.push("/a/picture.png".into());
                app.toast = None;
                let ticket = app.terminal.update(cx, |t, cx| {
                    let ticket = t.reserve_paste(cx);
                    t.uploading(ticket);
                    ticket
                });
                app.message(Msg::Files(FilesMsg::Done(ticket, target, result)), cx);
                app.toast.clone()
            })
        };
        let ended = Some((olo_kit::tr!("Uploaded, nothing typed: that terminal ended. In {}’s folder: {}", "a", "/a/picture.png"), false));
        let before = ask(&w, |app, _| app.agents.clone());
        push(&w, ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: Some("a".into()) });
        let next = before.clone();
        ask(&w, move |app, _| app.agents = before);
        assert_eq!(done("a"), ended);
        ask(&w, |app, _| app.term_sync.connected_again());
        show(&w, "a");
        assert_eq!(host.attaches(2), 2);
        host.snapshot(1, "a", "ready", 2);
        answered_all(&w);
        assert_eq!(done("a"), ended);
        let mut next = next[0].clone();
        next.pty_id = Some("a2".into());
        next.updated_at += 1;
        push(&w, ServerPush::AgentUpdated(next));
        assert_eq!(host.attaches(3), 3);
        host.snapshot(2, "a2", "again", 1);
        answered_all(&w);
        push(&w, ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: None });
        assert_eq!(done("a2"), None);
        assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"/a/picture.png ");
        assert!(writer.try_recv().is_err());
        w.close();
    }

    /// A run that ended while another agent was shown, or while the app was away from its
    /// host, is attached again as ended, packed or not, before any news of the agent: its
    /// last screen is shown, and an upload that finishes then types nothing into it. (Back
    /// from another agent, the app had been told of the end by nothing, and the paths went
    /// into the ended run.)
    #[test]
    fn an_upload_back_on_a_run_that_ended_while_away_types_nothing() {
        use olo_armada_proto::files::FileAnswer;
        use std::io::{Read as _, Write as _};
        let _lint = olo_kit::lint::Lint::new();
        for (reconnect, packed) in [(false, false), (false, true), (true, false)] {
            let (w, mut host, _dir) = window("paste-away", &["a", "b"]);
            let writer = start(&w);
            assert_eq!(host.attaches(1), 1);
            host.snapshot(0, "a", "ready", 1);
            answered_all(&w);
            let reply = ask(&w, move |app, cx| {
                let mut status = crate::projects::test_host::status(true);
                status.files = true;
                if packed {
                    status.helm_preview = olo_armada_proto::helm_preview::VERSION;
                }
                app.status = Some(status);
                let ticket = app.terminal.update(cx, |t, cx| t.reserve_paste(cx));
                app.file_reply(ticket, cx).unwrap()
            });
            reply(crate::transfers::Clipboard::Picture { mime: "image/png".into(), bytes: vec![4, 5] });
            let (_, mut put) = host.uploads.recv_timeout(WAIT).unwrap();
            put.set_read_timeout(Some(WAIT)).unwrap();
            writeln!(put, "{}", serde_json::to_string(&FileAnswer::go_on()).unwrap()).unwrap();
            let mut bytes = [0; 2];
            put.read_exact(&mut bytes).unwrap();
            let back = if reconnect {
                ask(&w, |app, _| app.term_sync.connected_again());
                1
            } else {
                show(&w, "b");
                assert_eq!(host.attaches(2), 2);
                host.snapshot(1, "b", "other", 1);
                answered_all(&w);
                2
            };
            show(&w, "a");
            assert_eq!(host.attaches(back + 1), back + 1);
            host.last_screen(back, "a", "final", 2, packed);
            answered_all(&w);
            assert_eq!(copy(&w).0, "final", "packed {packed}");
            let saved = FileAnswer { path: Some("/a/picture.png".into()), ..FileAnswer::go_on() };
            writeln!(put, "{}", serde_json::to_string(&saved).unwrap()).unwrap();
            let until = Instant::now() + WAIT;
            while ask(&w, |app, _| app.upload.is_some()) {
                assert!(Instant::now() < until, "upload did not finish");
                std::thread::sleep(Duration::from_millis(10));
            }
            let ended = olo_kit::tr!("Uploaded, nothing typed: that terminal ended. In {}’s folder: {}", "a", "/a/picture.png");
            assert_eq!(ask(&w, |app, _| app.toast.clone()), Some((ended, false)), "reconnect {reconnect}, packed {packed}");
            assert!(writer.try_recv().is_err());
            w.close();
        }
    }

    /// Nothing typed while the screen was coming, nor text asked of the clipboard and the
    /// keys behind it, reaches a run known to have ended (the host said so, or the agent's
    /// news did), in any order of the end, the attach and the clipboard's answer; nor what
    /// is typed after. Its last screen is shown.
    /// A late end of that run leaves the next run's paste and keys alone. (A Return held
    /// for the run, or queued behind a paste, was sent once its ended screen came.)
    #[test]
    fn nothing_held_or_pasted_reaches_a_run_known_to_have_ended() {
        let _lint = olo_kit::lint::Lint::new();
        let exit = |w: &WindowHandle<ArmadaApp>, pty: &str| push(w, ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: Some(pty.into()) });
        // (The agent's news that its run ended, with the run's id: from an older host, which
        // pushes no end by id, or before the host's push.)
        let news = |w: &WindowHandle<ArmadaApp>| {
            let mut ended = ask(w, |app, _| app.agents[0].clone());
            ended.state = AgentState::Exited { code: 0 };
            ended.updated_at += 1;
            push(w, ServerPush::AgentUpdated(ended));
        };
        for order in ["said in the attach", "pushed during the attach", "news during the attach", "clipboard before the attach", "pushed before the clipboard", "news before the clipboard"] {
            let (w, mut host, _dir) = window("held-ended", &["a"]);
            let writer = start(&w);
            let live = ask(&w, |app, _| app.agents[0].state.clone());
            assert_eq!(host.attaches(1), 1);
            let mut screen = "final";
            let pending = match order {
                "said in the attach" => {
                    enter(&w);
                    host.last_screen(0, "a", screen, 1, false);
                    None
                }
                "pushed during the attach" => {
                    enter(&w);
                    exit(&w, "a");
                    host.snapshot(0, "a", screen, 1);
                    None
                }
                "news during the attach" => {
                    enter(&w);
                    news(&w);
                    host.snapshot(0, "a", screen, 1);
                    None
                }
                "clipboard before the attach" => {
                    let reply = read(&w);
                    enter(&w);
                    host.last_screen(0, "a", screen, 1, false);
                    Some(reply)
                }
                _ => {
                    screen = "ready";
                    host.snapshot(0, "a", screen, 1);
                    answered_all(&w);
                    let reply = read(&w);
                    enter(&w);
                    if order == "news before the clipboard" { news(&w) } else { exit(&w, "a") }
                    Some(reply)
                }
            };
            answered_all(&w);
            if let Some(reply) = pending {
                reply(Clipboard::Text("one".into()));
            }
            text(&w, "z");
            assert!(writer.try_recv().is_err(), "{order}");
            assert_eq!(copy(&w).0, screen, "{order}");

            let mut next = ask(&w, |app, _| app.agents[0].clone());
            next.pty_id = Some("a2".into());
            next.state = live;
            next.updated_at += 1;
            push(&w, ServerPush::AgentUpdated(next));
            assert_eq!(host.attaches(2), 2);
            host.snapshot(1, "a2", "again", 1);
            answered_all(&w);
            let reply = read(&w);
            enter(&w);
            exit(&w, "a");
            reply(Clipboard::Text("two".into()));
            let mut sent = Vec::new();
            while sent.len() < 4 {
                let write = writer.recv_timeout(WAIT).unwrap();
                assert_eq!(write.pty_id.as_deref(), Some("a2"), "{order}");
                sent.extend(write.bytes);
            }
            assert_eq!(sent, b"two\r", "{order}");
            assert!(writer.try_recv().is_err());
            w.close();
        }
    }

    /// Typing at an ended run is neither sent nor drawn ahead of its echo, which never
    /// comes, and what was drawn so is taken away as it ends. (Drawn, a letter stayed on
    /// the last screen.) The next run is typed into as before.
    #[test]
    fn typing_after_the_end_is_neither_sent_nor_drawn() {
        let _lint = olo_kit::lint::Lint::new();
        let later = |w: &Window, ms: u64| ask(w, move |app, cx| app.terminal.update(cx, |t, _| t.redraw_time = t.redraw_time.map(|now| now + Duration::from_millis(ms))));
        let predicted = |w: &Window| {
            painted(w);
            ask(w, |app, cx| app.terminal.read(cx).predicted())
        };
        for end in ["named", "news", "listing"] {
            let (w, mut host, _dir) = window("predict-ended", &["a"]);
            let writer = start(&w);
            let live = ask(&w, |app, _| app.agents[0].state.clone());
            assert_eq!(host.attaches(1), 1);
            host.snapshot(0, "a", "$ ", 1);
            answered_all(&w);
            assert_eq!(painted(&w), "$");
            text(&w, "h");
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"h");
            later(&w, 300);
            push(&w, output("a", "a", 2, b"h"));
            assert_eq!(painted(&w), "$ h");
            later(&w, 100);
            text(&w, "e");
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"e");
            assert_eq!(predicted(&w), "e", "{end}: after a slow echo, the next letter is drawn ahead of its own");
            if end == "named" {
                push(&w, ServerPush::PtyExited { tree_id: "t".into(), handle: "a".into(), code: 0, pty_id: Some("a".into()) });
            } else {
                let mut ended = ask(&w, |app, _| app.agents[0].clone());
                ended.state = AgentState::Exited { code: 0 };
                ended.updated_at += 1;
                if end == "news" {
                    push(&w, ServerPush::AgentUpdated(ended));
                } else {
                    listed(&w, ended);
                }
            }
            assert_eq!(predicted(&w), "", "{end}: the letter drawn ahead stayed after the end");
            later(&w, 100);
            text(&w, "y");
            assert_eq!(predicted(&w), "", "{end}: a letter typed after the end was drawn");
            assert_eq!(painted(&w), "$ h", "{end}");
            assert!(writer.try_recv().is_err(), "{end}: a letter typed after the end was sent");

            let mut next = ask(&w, |app, _| app.agents[0].clone());
            next.pty_id = Some("a2".into());
            next.state = live;
            next.updated_at += 1;
            push(&w, ServerPush::AgentUpdated(next));
            assert_eq!(host.attaches(2), 2);
            host.snapshot(1, "a2", "$ ", 1);
            answered_all(&w);
            text(&w, "z");
            let write = writer.recv_timeout(WAIT).unwrap();
            assert_eq!((write.pty_id.as_deref(), write.bytes.as_slice()), (Some("a2"), b"z".as_slice()), "{end}");
            w.close();
        }
    }

    /// A listing that says the run attached is running lets typing through at once, with no
    /// other news or attach. (A run attached while its agent's news still said the last run
    /// ended counted as ended; a listing that said it ran left every key dropped until some
    /// other news came.)
    #[test]
    fn a_listing_that_says_the_run_attached_is_running_takes_typing() {
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("listing-run", &["a"]);
        let writer = start(&w);
        let live = ask(&w, |app, _| app.agents[0].state.clone());
        assert_eq!(host.attaches(1), 1);
        host.snapshot(0, "a", "ready", 1);
        answered_all(&w);
        let mut ended = ask(&w, |app, _| app.agents[0].clone());
        ended.state = AgentState::Exited { code: 0 };
        ended.updated_at += 1;
        push(&w, ServerPush::AgentUpdated(ended));
        // The next run's screen comes before anything says that it runs.
        show(&w, "a");
        assert_eq!(host.attaches(2), 2);
        host.snapshot(1, "a2", "again", 1);
        answered_all(&w);
        text(&w, "x");
        assert!(writer.try_recv().is_err(), "nothing yet said that a2 runs");
        let mut running = ask(&w, |app, _| app.agents[0].clone());
        assert_eq!(running.pty_id.as_deref(), Some("a2"));
        running.state = live;
        running.updated_at += 1;
        // (Counted where the window asks, before a worker takes the ask to the host.)
        let asked = ask(&w, |app, _| app.term_sync.attachment());
        listed(&w, running);
        text(&w, "z");
        let write = writer.recv_timeout(WAIT).unwrap();
        assert_eq!((write.pty_id.as_deref(), write.bytes.as_slice()), (Some("a2"), b"z".as_slice()));
        assert_eq!(ask(&w, |app, _| app.term_sync.attachment()), asked, "the listing asked for the terminal again");
        w.close();
    }

    #[test]
    fn control_c_interrupts_only_the_visible_run_while_output_is_missing() {
        let _lint = olo_kit::lint::Lint::new();
        let (w, mut host, _dir) = window("gap-interrupt", &["a"]);
        let writer = start(&w);
        host.attaches(1);
        host.snapshot(0, "a", "busy", 1);
        answered_all(&w);
        push(&w, output("a", "a", 3, b"more"));
        host.attaches(2);
        text(&w, "unfinished");
        ask(&w, |app, cx| app.terminal.update(cx, |t, _| *t.redraw_time.as_mut().unwrap() += Duration::from_secs(3)));
        press(&w, "ctrl-c");
        let write = writer.try_recv().expect("Ctrl+C waited for the missing output");
        assert_eq!(write.pty_id.as_deref(), Some("a"));
        assert_eq!(write.bytes, b"\x03");
        assert!(matches!(&write.keys[..], [key] if key.ctrl && key.key == "c"));

        // The old screen can still be visible when the list names a new run.
        ask(&w, |app, _| app.agents[0].pty_id = Some("replacement".into()));
        press(&w, "ctrl-c");
        host.snapshot(1, "replacement", "ready", 1);
        answered_all(&w);
        assert!(writer.try_recv().is_err(), "input escaped to a replacement terminal");
        w.close();
    }

    #[test]
    fn a_gap_or_reconnect_holds_typing_for_the_same_run() {
        let _lint = olo_kit::lint::Lint::new();
        for kind in ["gap", "refresh", "reconnect", "failure", "replacement"] {
            let (w, mut host, _dir) = window("gap-input", &["a"]);
            let writer = start(&w);
            assert_eq!(host.attaches(1), 1);
            host.snapshot(0, "a", "before", 1);
            answered_all(&w);
            text(&w, "echo ");
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"echo ");
            let pending = (kind == "refresh").then(|| read(&w));
            if kind == "reconnect" {
                ask(&w, |app, _| app.term_sync.connected_again());
                show(&w, "a");
            } else {
                if kind == "refresh" { show(&w, "a"); }
                push(&w, output("a", "a", 3, b"gap"));
            }
            assert_eq!(host.attaches(2), 2);
            if let Some(reply) = pending {
                text(&w, "ne");
                reply(Clipboard::Text("o".into()));
                ask(&w, |_, _| ());
            } else {
                text(&w, "one");
            }
            assert!(writer.try_recv().is_err());
            assert_eq!(copy(&w).0, "before");
            if kind == "failure" {
                host.answer(true, 1, Err("snapshot_err"));
            } else {
                host.snapshot(1, if kind == "replacement" { "b" } else { "a" }, "after", 3);
            }
            answered_all(&w);
            if matches!(kind, "failure" | "replacement") {
                assert!(writer.try_recv().is_err());
                w.close();
                continue;
            }
            enter(&w);
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"one", "{kind}");
            assert_eq!(writer.recv_timeout(WAIT).unwrap().bytes, b"\r");
            w.close();
        }
    }
}

/// A host's terminal, 40 × 10, and what the host pushes of it, numbered as its changes are.
struct HostTerminal {
    term: GhosttyTerminal,
    handle: String,
    pty: String,
    seq: u64,
    written: usize,
}

impl HostTerminal {
    fn new(handle: &str, pty: &str, lines: u32) -> HostTerminal {
        let mut term = GhosttyTerminal::new(40, 10).unwrap();
        term.set_scrollback_lines(lines as usize).unwrap();
        HostTerminal { term, handle: handle.into(), pty: pty.into(), seq: 0, written: 0 }
    }

    /// Its program writes `lines` numbered lines more.
    fn writes(&mut self, lines: usize) -> ServerPush {
        let out: String = (self.written + 1..=self.written + lines).map(|n| format!("line {n}\r\n")).collect();
        self.written += lines;
        self.seq += 1;
        self.term.vt_write(out.as_bytes());
        output(&self.handle, &self.pty, self.seq, out.as_bytes())
    }

    /// It keeps `lines` lines of history from here.
    fn keeps(&mut self, lines: u32) -> ServerPush {
        self.seq += 1;
        self.term.set_scrollback_lines(lines as usize).unwrap();
        ServerPush::PtyScrollback { tree_id: "t".into(), handle: self.handle.clone(), pty_id: self.pty.clone(), seq: self.seq, lines }
    }

    /// What an attach taken now is answered with.
    fn snapshot(&self, ended: bool) -> Held {
        Ok(ResponseData::PtyAttached { pty_id: self.pty.clone(), snapshot: self.term.encode_snapshot().unwrap(), cols: 40, rows: 10, seq: Some(self.seq), ended })
    }

    /// The first and last lines it holds, and how many.
    fn holds(&self) -> (String, String, usize) {
        ends_of(&self.term.format(olo_rex_vt::FormatKind::Plain, false, true).unwrap())
    }
}

/// The first and last lines of `text`, blank ones left out, and how many there are.
fn ends_of(text: &str) -> (String, String, usize) {
    let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    (lines.first().copied().unwrap_or_default().into(), lines.last().copied().unwrap_or_default().into(), lines.len())
}

/// The host's number of lines, pushed once every terminal keeps it: in no order with what is
/// pushed of a terminal, whose output can still be on its way.
fn host_keeps(lines: u32) -> ServerPush {
    ServerPush::ScrollbackChanged { lines }
}

/// The host's listing of six jobs, `j0` to `j5`, on terminals: all running, or `ended` one
/// finished.
fn jobs_listing(ended: Option<usize>) -> Vec<olo_armada_proto::JobRecord> {
    (0..6)
        .map(|n| {
            let (id, status) = (format!("j{n}"), if ended == Some(n) { "succeeded" } else { "running" });
            serde_json::from_value(serde_json::json!({
                "job_id": id, "tree_id": "t", "requested_by": "@dana", "name": id, "command": ["sh", "migrate"], "cwd": "/var/tmp", "status": status, "created_at": 1, "started_at": 1, "tty": true
            }))
            .unwrap()
        })
        .collect()
}

/// The app's Jobs view showing the first of [`jobs_listing`]'s jobs, all running.
fn show_jobs(window: &WindowHandle<ArmadaApp>) {
    ask(window, |app, cx| {
        app.people.present(7);
        app.jobs = jobs_listing(None);
        app.jobs_pane.chosen = Some("j0".into());
        app.command("tab.board", cx);
        app.board_pane.view = crate::board::BoardView::Jobs;
        cx.invalidate();
    });
}

/// The window's copy of a terminal, an agent's or a job's, holds the lines its host does as
/// the host comes to keep fewer or more: whatever the program wrote around each change, with
/// the host's own number pushed ahead of output still on its way, and whether the change is
/// in the snapshot, after it or on a copy in step. A run that has ended isn't asked for again
/// where nothing is missing after its snapshot. (The copy took the host's number as it came.
/// Lowered and raised again as a run's last output was on its way, it kept 3,000 lines the
/// host had let go; raised twice before its snapshot was taken, it was cut to the number
/// between, and lost lines the host kept.)
#[test]
fn a_copy_holds_its_hosts_lines_through_each_change_of_the_scrollback() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("term-scrollback", &["a0", "a1", "a2"]);
    let at = olo_armada_proto::DaemonStatus { scrollback_lines: Some(50_000), ..crate::projects::test_host::status(true) };
    ask(&window, move |app, _| app.status = Some(at));
    for job in [false, true] {
        let what = if job { "a job" } else { "an agent" };
        let shown = |host: &mut PtyHost, n: usize| -> (usize, String) {
            let k = n + if job { 3 } else { 0 };
            if !job {
                show(&window, &format!("a{n}"));
            } else if n == 0 {
                show_jobs(&window);
            } else {
                ask(&window, move |app, cx| {
                    app.jobs_pane.chosen = Some(format!("j{n}"));
                    cx.invalidate();
                });
            }
            assert_eq!(host.attaches(k + 1), k + 1, "{what}'s terminal {n} was never asked for");
            (k, if job { olo_armada_proto::job_handle(&format!("j{n}")) } else { format!("a{n}") })
        };
        let asking = move |app: &mut ArmadaApp| if job { app.job_terminal_asked().is_some() } else { app.term_sync.waiting() };
        let answered = |host: &PtyHost, k: usize, answer: Held| {
            host.answer(true, k, answer);
            let end = Instant::now() + WAIT;
            while ask(&window, move |app, _| asking(app)) {
                assert!(Instant::now() < end, "{what}'s attach {k} was asked for again, or its answer never taken (hang guard)");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let copy_holds = || ends_of(&if job { job_copy(&window) } else { copy(&window) }.0);
        let exited = |term: &HostTerminal| push(&window, ServerPush::PtyExited { tree_id: "t".into(), handle: term.handle.clone(), code: 0, pty_id: Some(term.pty.clone()) });

        // (Lowered, raised again and ended while the snapshot from before is on its way.)
        let (k, handle) = shown(&mut host, 0);
        let mut term = HostTerminal::new(&handle, &format!("p{k}"), 50_000);
        term.writes(15_000);
        let before = term.snapshot(false);
        let last = [term.writes(3_000), term.keeps(10_000), term.keeps(50_000)];
        push(&window, host_keeps(10_000));
        push(&window, host_keeps(50_000));
        last.into_iter().for_each(|p| push(&window, p));
        exited(&term);
        answered(&host, k, before);
        assert_eq!(copy_holds(), term.holds(), "{what}'s, lowered and raised as its snapshot was on its way");

        // (Raised twice before the snapshot is taken, all of it told while the attach is out.)
        let (k, handle) = shown(&mut host, 1);
        let mut term = HostTerminal::new(&handle, &format!("p{k}"), 10_000);
        push(&window, host_keeps(25_000));
        push(&window, host_keeps(50_000));
        for change in [term.keeps(25_000), term.keeps(50_000), term.writes(35_000)] {
            push(&window, change);
        }
        answered(&host, k, term.snapshot(true));
        assert_eq!(term.holds().0, "line 1");
        assert_eq!(copy_holds(), term.holds(), "{what}'s, raised twice before its snapshot was taken");

        // (A copy in step.)
        let (k, handle) = shown(&mut host, 2);
        let mut term = HostTerminal::new(&handle, &format!("p{k}"), 50_000);
        term.writes(15_000);
        answered(&host, k, term.snapshot(false));
        for (lines, changes) in [(10_000, [term.writes(2_000), term.keeps(10_000), term.writes(3_000)]), (25_000, [term.writes(3_000), term.keeps(25_000), term.writes(9_000)])] {
            push(&window, host_keeps(lines));
            changes.into_iter().for_each(|p| push(&window, p));
        }
        assert_eq!(copy_holds(), term.holds(), "{what}'s, lowered then raised in step");
        assert!(!ask(&window, move |app, _| asking(app)), "{what}'s copy in step was asked for again");
        push(&window, host_keeps(50_000));
    }
    assert_eq!(host.attaches_in(7, Duration::ZERO), 6, "a terminal was asked for twice");
    window.close();
}

/// Keys typed into an agent's terminal while its snapshot is coming, before and after one with
/// a change missing after it (which is asked for again), reach its program in the order typed
/// once the whole snapshot is in. (The snapshot passed over let go of what was typed before
/// it: only what came after reached the shell.)
#[test]
fn keys_typed_around_a_snapshot_asked_for_again_reach_the_shell_in_order() {
    use olo_kit::TextInput as _;
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("keys-asked-again", &["a"]);
    hold_redraw(&window);
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, _| {
        app.pty_tx = tx;
        app.status = Some(crate::projects::test_host::status(true));
        app.agents[0].cli = CliKind::Command;
        app.agents[0].pty_id = Some("p1".into());
    });
    show(&window, "a");
    assert_eq!(host.attaches(1), 1);
    let typed = |text: &'static str| {
        ask(&window, move |app, cx| {
            app.terminal.update(cx, |t, cx| {
                t.take_keyboard(cx);
                t.insert_text(text, cx);
            })
        })
    };
    typed("echo ");
    push(&window, output("a", "p1", 3, b"$ "));
    host.snapshot(0, "p1", "", 1);
    assert_eq!(host.attaches(2), 2, "a snapshot with a change missing wasn't asked for again");
    typed("pwd");
    ask(&window, |_, cx| cx.headless_key_event(olo_kit::KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held: false })).recv_timeout(WAIT).unwrap();
    ask(&window, |_, _| ());
    assert!(writer.try_recv().is_err(), "keys went out before the terminal came");
    host.snapshot(1, "p1", "$ ", 3);
    assert_eq!(writer.recv_timeout(WAIT).map(|w| w.bytes), Ok(b"echo pwd\r".to_vec()));
    assert!(writer.try_recv().is_err());
    window.close();
}

/// A press and release of `button` in the middle of `node`.
fn click(window: &WindowHandle<ArmadaApp>, node: &olo_kit_base::commands::UiNode, button: MouseButton) {
    let at = point(px(node.x + node.width / 2.0), px(node.y + node.height / 2.0));
    ask(window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
    for down in [true, false] {
        ask(window, move |_, cx| cx.headless_button(at, button, down)).recv_timeout(WAIT).unwrap();
    }
    ask(window, |_, _| ());
}

/// What a control of a terminal's lock offers, by its words (English or the person's).
fn offers(words: &str, enabled: bool) -> &'static str {
    let is = |said: &'static str| words == said || words == olo_kit::words::tr(said);
    match (is("Unlock Terminal…"), is("Lock Terminal"), enabled) {
        (true, _, true) => "Unlock",
        (true, _, false) => "Unlock, greyed",
        (_, true, true) => "Lock",
        (_, true, false) => "Lock, greyed",
        _ => "nothing",
    }
}

/// The lock's button on the Output heading, as drawn.
fn lock_button(window: &WindowHandle<ArmadaApp>) -> Option<olo_kit_base::commands::UiNode> {
    ask(window, |_, _| ());
    olo_kit::lint::nodes(window).into_iter().find(|n| n.role == "Button" && offers(n.name.as_deref().unwrap_or_default(), true) != "nothing")
}

/// The menu that a press on what is drawn as `role` (named `name`) opens, put away again.
fn menu_of(window: &WindowHandle<ArmadaApp>, role: &str, name: Option<&'static str>, button: MouseButton) -> olo_kit::Menu {
    let named = |said: Option<&str>| name.is_none_or(|name| said == Some(olo_kit::words::tr(name)));
    let node = olo_kit::lint::nodes(window).into_iter().find(|n| n.role == role && named(n.name.as_deref())).expect("what opens the menu is drawn");
    click(window, &node, button);
    let menu = ask(window, |_, cx| olo_kit::menu::shown(cx)).expect("a press opened no menu");
    ask(window, |_, cx| olo_kit::menu::put_away(cx));
    ask(window, |_, _| ());
    menu
}

/// What each place that has the lock of the job's terminal shown offers: the button on the
/// Output heading, More's menu, the terminal's own menu and the Job menu.
fn lock_offers(window: &WindowHandle<ArmadaApp>) -> [&'static str; 4] {
    let item = |menu: &olo_kit::Menu| {
        menu.items
            .iter()
            .find_map(|item| match item {
                olo_kit::menu::MenuItem::Action(a) if ["job.toggle_lock", "toggle-lock"].contains(&a.command.as_str()) => Some(offers(&a.label, a.enabled)),
                _ => None,
            })
            .unwrap_or("nothing")
    };
    let button = lock_button(window).map_or("nothing", |n| offers(n.name.as_deref().unwrap_or_default(), n.enabled));
    let bar = ask(window, |app, cx| app.menus(cx));
    [
        button,
        item(&menu_of(window, "Button", Some("More"), MouseButton::Left)),
        item(&menu_of(window, "Terminal", None, MouseButton::Right)),
        bar.iter().map(item).find(|offered| *offered != "nothing").unwrap_or("nothing"),
    ]
}

/// The question about unlocking a terminal, where it is open over the window, answered with
/// its button `choice` (0 unlocks, 1 cancels): whether it was open.
fn answer_unlock(window: &WindowHandle<ArmadaApp>, choice: usize) -> bool {
    use olo_kit::widgets::alert::{Alert, AlertMessage};
    // (Its window is on this one's looper: another test's is on another.)
    let looper = ask(window, |_, _| std::thread::current().id());
    let open = olo_kit::ask_windows_with(WAIT, move |cx, reply| {
        if std::thread::current().id() == looper {
            cx.flush_then(move |cx| {
                if olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Unlock Terminal"))) {
                    let _ = reply.send(olo_kit::LocalWindow::<Alert>::of(cx).handle(cx));
                }
            });
        }
    });
    for alert in &open {
        alert.update(move |alert, cx| alert.message(AlertMessage::Choose(choice), cx));
    }
    ask(window, |_, _| ());
    ask(window, |_, _| ());
    !open.is_empty()
}

/// What a person's typing in the job's terminal shown sends: a letter typed in the view, and
/// one whose message was on its way already.
fn job_typing_sends(window: &WindowHandle<ArmadaApp>, writer: &mpsc::Receiver<crate::PtyWrite>) -> Vec<(String, Option<String>)> {
    use olo_kit::TextInput as _;
    ask(window, |app, cx| {
        app.jobs_pane.output.update(cx, |t, cx| t.insert_text("a", cx));
        app.message(Msg::Jobs(crate::jobs_view::JobsMsg::Typed(b"b".to_vec(), 0)), cx);
    });
    ask(window, |_, _| ());
    let mut sent: Vec<_> = writer.try_iter().map(|w| (String::from_utf8_lossy(&w.bytes).into_owned(), w.pty_id)).collect();
    sent.sort();
    sent
}

/// What a test saw that isn't what it is to be, each case told: one that fails hides none
/// after it.
#[derive(Default)]
struct Wrong(Vec<String>);

impl Wrong {
    fn unless<T: PartialEq + std::fmt::Debug>(&mut self, seen: T, right: T, case: &str) {
        if seen != right {
            self.0.push(format!("{case}: {seen:?}, not {right:?}"));
        }
    }
}

/// A job's terminal shown live can be unlocked and typed into only while the window holds a
/// whole copy of it. Till the first is in, and from a change missing till the next, every
/// place that unlocks it is greyed, no question about it opens or takes hold, and what is
/// typed goes nowhere. One unlocked before can be locked all the while, and stays unlocked
/// for the copy after. (Its buttons took a press as it was being read, so it came unlocked,
/// and past a missing change it was typed into over a screen no longer its host's.)
#[test]
fn a_jobs_terminal_is_unlocked_and_typed_into_only_while_its_copy_is_whole() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("job-lock-whole", &[]);
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, _| app.pty_tx = tx);
    let handle = olo_armada_proto::job_handle("j0");
    let keeps = |seq| ServerPush::PtyScrollback { tree_id: "t".into(), handle: olo_armada_proto::job_handle("j0"), pty_id: "p2".into(), seq, lines: 25_000 };
    let toggle = || ask(&window, |app, cx| app.message(Msg::Jobs(crate::jobs_view::JobsMsg::ToggleLock), cx));
    let locked = || ask(&window, |app, cx| app.jobs_pane.output.read(cx).is_locked());
    let answered = || {
        let end = Instant::now() + WAIT;
        while ask(&window, |app, _| app.job_terminal_asked().is_some()) {
            assert!(Instant::now() < end, "an attach's answer was never taken (hang guard)");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let greyed = ["Unlock, greyed"; 4];
    let nowhere = Vec::<(String, Option<String>)>::new();
    let both = || vec![("a".to_owned(), Some("p2".to_owned())), ("b".to_owned(), Some("p2".to_owned()))];
    let mut wrong = Wrong::default();

    // (Being read: its first attach out, then asked again, a change missing after the answer.)
    show_jobs(&window);
    assert_eq!(host.attaches(1), 1, "the job's terminal was never asked for");
    for again in [false, true] {
        let case = if again { "asked for again before a whole copy" } else { "asked for" };
        if again {
            push(&window, output(&handle, "p2", 3, b"$ "));
            host.snapshot(0, "p2", "", 1);
            assert_eq!(host.attaches(2), 2, "a job's snapshot with a change missing wasn't asked for again");
        }
        wrong.unless(lock_offers(&window), greyed, &format!("{case}, its lock's button and menus"));
        toggle();
        wrong.unless(answer_unlock(&window, 1), false, &format!("{case}, the question open"));
        wrong.unless(job_typing_sends(&window, &writer), nowhere.clone(), &format!("{case}, typing"));
    }

    // (Whole: unlocked by its button and the question's.)
    host.snapshot(1, "p2", "$ ", 3);
    assert_eq!(job_copy_comes_to(&window, "$"), "$");
    let unlock = |wrong: &mut Wrong, case: &str| {
        wrong.unless(lock_offers(&window), ["Unlock"; 4], case);
        click(&window, &lock_button(&window).expect("the lock's button is drawn"), MouseButton::Left);
        assert!(answer_unlock(&window, 0), "{case}: the button asked nothing");
        assert!(!locked(), "{case}: the question's Unlock left it locked");
    };
    unlock(&mut wrong, "whole");
    wrong.unless(job_typing_sends(&window, &writer), both(), "unlocked, typing");

    // (Change 4 missing, unlocked: nothing typed goes till the next whole copy, after a
    // refusal either.)
    push(&window, keeps(5));
    assert_eq!(host.attaches(3), 3, "a change missing asked nothing");
    wrong.unless(lock_offers(&window), ["Lock"; 4], "a change missing, unlocked, its lock's button and menus");
    wrong.unless(job_typing_sends(&window, &writer), nowhere.clone(), "a change missing, typing");
    host.answer(true, 2, Err("snapshot_err"));
    answered();
    wrong.unless(job_typing_sends(&window, &writer), nowhere.clone(), "its snapshot refused, typing");
    push(&window, output(&handle, "p2", 6, b"ls"));
    assert_eq!(host.attaches(4), 4, "a terminal refused wasn't asked for as its program wrote");
    host.snapshot(3, "p2", "$ ls", 6);
    assert_eq!(job_copy_comes_to(&window, "$ ls"), "$ ls");
    wrong.unless(job_typing_sends(&window, &writer), both(), "whole again, still unlocked, typing");

    // (Change 7 missing: locked meanwhile, it can't be unlocked till it is whole.)
    push(&window, keeps(8));
    assert_eq!(host.attaches(5), 5, "a change missing asked nothing");
    click(&window, &lock_button(&window).expect("the lock's button is drawn"), MouseButton::Left);
    wrong.unless(locked(), true, "a change missing, locked by its button");
    wrong.unless(lock_offers(&window), greyed, "a change missing, locked, its lock's button and menus");
    toggle();
    wrong.unless(answer_unlock(&window, 1), false, "a change missing, locked, the question open");
    // (What the question's Unlock sends the view.)
    ask(&window, |app, cx| app.jobs_pane.output.update(cx, |t, cx| t.message(crate::terminal_view::TermMsg::Command("unlocked".into()), cx)));
    wrong.unless(locked(), true, "a change missing, locked, an Unlock come late");
    host.snapshot(4, "p2", "$ ls", 8);
    answered();
    if !locked() {
        toggle();
    }

    // (Asked with a whole copy, answered past change 9 missing.)
    wrong.unless(lock_offers(&window), ["Unlock"; 4], "whole again, locked");
    toggle();
    push(&window, keeps(10));
    assert_eq!(host.attaches(6), 6, "a change missing asked nothing");
    assert!(answer_unlock(&window, 0), "the button asked nothing");
    wrong.unless(locked(), true, "asked before a change went missing, answered after");

    host.snapshot(5, "p2", "$ kept", 10);
    assert_eq!(job_copy_comes_to(&window, "$ kept"), "$ kept");
    wrong.unless(lock_offers(&window), ["Unlock"; 4], "the last complete copy");
    ask(&window, |app, cx| {
        app.connected_host_id = Some("build".into());
        app.connection_gone(1, None, cx);
    });
    assert_eq!(job_copy(&window).0, "$ kept", "keep the last screen while reconnecting");
    wrong.unless(lock_offers(&window), greyed, "a disconnected job");
    window.close();
    assert!(wrong.0.is_empty(), "{:#?}", wrong.0);
}

/// A job whose program has ended while its terminal is shown live keeps its last screen, its
/// lock greyed, and takes nothing typed, from the first word of the end: pushed before the
/// snapshot came, said in the answer alone, pushed to a terminal unlocked, or said by the
/// listing alone. An older listing after it says that the job runs. A press on its lock and
/// an answer to unlock it, handled right behind that word before anything is drawn, do
/// nothing either. Another terminal's end changes nothing. (What was typed went to a terminal
/// whose program had ended till the listing said so, and again after an older one.)
#[test]
fn a_job_whose_program_has_ended_keeps_its_picture_and_takes_no_keys() {
    use crate::jobs_view::{Attach, JobsMsg};
    let _lint = olo_kit::lint::Lint::new();
    let (window, mut host, _dir) = window("job-ended-shown", &[]);
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, _| app.pty_tx = tx);
    let mut wrong = Wrong::default();
    let hows = [
        "its end pushed before its snapshot",
        "its end said in the answer alone",
        "its end pushed, unlocked",
        "its end pushed, a press right behind it",
        "its end pushed before its snapshot, a press right behind that",
        "its end listed alone, a press right behind it",
    ];
    for (n, how) in hows.into_iter().enumerate() {
        if n == 0 {
            show_jobs(&window);
        } else {
            ask(&window, move |app, cx| {
                app.jobs_pane.chosen = Some(format!("j{n}"));
                cx.invalidate();
            });
        }
        assert_eq!(host.attaches(n + 1), n + 1, "job {n}'s terminal was never asked for");
        let pty = format!("p{n}");
        let exited = |pty: &str| ServerPush::PtyExited { tree_id: "t".into(), handle: olo_armada_proto::job_handle(&format!("j{n}")), code: 0, pty_id: Some(pty.into()) };
        let ends = |pty: &str| push(&window, exited(pty));
        // (All handled in one turn: no frame is drawn between them. Whether the press opened
        // the question, and whether an Unlock from one took hold.)
        let with_a_press_behind = |msg: Msg| {
            let unlocked = ask(&window, move |app, cx| {
                app.message(msg, cx);
                app.message(Msg::Jobs(JobsMsg::ToggleLock), cx);
                app.jobs_pane.output.update(cx, |t, cx| {
                    t.message(crate::terminal_view::TermMsg::Command("unlocked".into()), cx);
                    matches!(t.lock(), crate::terminal_view::Lock::Unlocked(_))
                })
            });
            (answer_unlock(&window, 1), unlocked)
        };
        let neither = (false, false);
        let list = |ended| ask(&window, move |app, cx| app.message(Msg::JobsLoaded(app.connect_generation, "t".into(), Some(jobs_listing(ended)), None, None), cx));
        // (To type, a person unlocks it first, where they can.)
        let typing = || {
            if let Some(button) = lock_button(&window).filter(|b| b.enabled && offers(b.name.as_deref().unwrap_or_default(), true) == "Unlock") {
                click(&window, &button, MouseButton::Left);
                answer_unlock(&window, 0);
            }
            job_typing_sends(&window, &writer)
        };
        if n == 0 || n == 4 {
            ends(&pty);
        }
        let says = format!("done {n}");
        match n {
            1 => host.last_screen(n, &pty, &says, 4, false),
            // (Handed to the window here, so that the press is right behind it.)
            4 => {
                let mut term = GhosttyTerminal::new(140, 50).unwrap();
                term.vt_write(says.as_bytes());
                let snapshot = Attach::Snapshot { pty_id: pty.clone(), seq: Some(4), bytes: term.encode_snapshot().unwrap(), ended: false };
                let asked = ask(&window, |app, _| app.job_terminal_asked()).expect("its attach is out");
                wrong.unless(with_a_press_behind(Msg::Jobs(JobsMsg::Attached(format!("j{n}"), asked, snapshot))), neither, &format!("{how}, the question open and unlocked"));
                // The window already has this reply. Close the pending request so
                // the next job can attach on the same legacy connection.
                host.answer(true, n, Err("drop_reply"));
            }
            _ => host.snapshot(n, &pty, &says, 4),
        }
        assert_eq!(job_copy_comes_to(&window, &says), says);
        match n {
            2 => {
                ends("p9");
                wrong.unless(typing(), vec![("a".into(), Some(pty.clone())), ("b".into(), Some(pty.clone()))], "another terminal's end, typing");
                ends(&pty);
            }
            3 => wrong.unless(with_a_press_behind(Msg::Push(Box::new(exited(&pty)))), neither, &format!("{how}, the question open and unlocked")),
            5 => {
                let visit = ask(&window, |app, _| app.connect_generation);
                let listing = Msg::JobsLoaded(visit, "t".into(), Some(jobs_listing(Some(n))), None, None);
                wrong.unless(with_a_press_behind(listing), neither, &format!("{how}, the question open and unlocked"));
            }
            _ => {}
        }
        for listed in [false, true] {
            let case = if listed { format!("{how}, listed as running after") } else { how.to_owned() };
            if listed {
                list(None);
            }
            wrong.unless(lock_offers(&window), ["Unlock, greyed"; 4], &format!("{case}, its lock's button and menus"));
            wrong.unless(typing(), Vec::new(), &format!("{case}, typing"));
            wrong.unless(job_copy(&window).0, says.clone(), &format!("{case}, its last screen"));
        }
    }
    assert_eq!(host.attaches_in(7, Duration::ZERO), 6, "a job that had ended was asked for again");
    window.close();
    assert!(wrong.0.is_empty(), "{:#?}", wrong.0);
}

/// A paste begun in a job's unlocked terminal while a change of its copy is missing is never
/// sent. Paste is greyed in the terminal's menu meanwhile, and one asked for all the same
/// sends neither the clipboard's text nor the Return pressed behind it, though both come once
/// the next whole copy is in. Whole, Paste is on, and its text goes ahead of the Return
/// behind it. (Asked for in the gap, both went to the program once the copy was whole.)
#[test]
fn a_paste_begun_while_a_jobs_copy_is_incomplete_is_never_sent() {
    // (In a process of its own: Paste is greyed with no text on the clipboard, and the tests
    // of a process share one.)
    if crate::command_keys::keys_of_run("term_sync::window_tests::a_paste_begun_while_a_jobs_copy_is_incomplete_is_never_sent").is_none() {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("on it".into()));
    let (tx, settled) = mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
    assert_eq!(settled.recv_timeout(WAIT).unwrap().as_deref(), Some("on it"));

    let (window, mut host, _dir) = window("job-paste-gap", &[]);
    let (tx, writer) = mpsc::channel();
    ask(&window, move |app, _| app.pty_tx = tx);
    // (Its clock held: a paste is given up two seconds after it was asked.)
    ask(&window, |app, cx| app.jobs_pane.output.update(cx, |t, _| t.redraw_time = Some(Instant::now())));
    let paste_on = || {
        let menu = menu_of(&window, "Terminal", None, MouseButton::Right);
        menu.items.iter().any(|item| matches!(item, olo_kit::menu::MenuItem::Action(a) if a.command.as_str() == "paste" && a.enabled))
    };
    // (Paste, Return, and the clipboard's answer once `meanwhile` is done: what is sent.)
    let pasted = |text: &'static str, meanwhile: &mut dyn FnMut()| {
        let reply = ask(&window, |app, cx| app.jobs_pane.output.update(cx, |t, cx| t.text_reply(cx)));
        ask(&window, |app, cx| {
            app.jobs_pane.output.update(cx, |t, cx| t.take_keyboard(cx));
            cx.headless_key("enter")
        })
        .recv_timeout(WAIT)
        .unwrap();
        ask(&window, |_, _| ());
        meanwhile();
        reply(crate::transfers::Clipboard::Text(text.into()));
        // (The view's turn, then the window's.)
        ask(&window, |_, _| ());
        ask(&window, |_, _| ());
        writer.try_iter().map(|w| (String::from_utf8(w.bytes).unwrap(), w.pty_id)).collect::<Vec<_>>()
    };
    let mut wrong = Wrong::default();

    show_jobs(&window);
    assert_eq!(host.attaches(1), 1, "the job's terminal was never asked for");
    host.snapshot(0, "p0", "$ ", 1);
    assert_eq!(job_copy_comes_to(&window, "$"), "$");
    ask(&window, |app, cx| app.jobs_pane.output.update(cx, |t, cx| t.message(crate::terminal_view::TermMsg::Command("unlocked".into()), cx)));
    wrong.unless(paste_on(), true, "whole, Paste on");

    // (Change 2 missing.)
    push(&window, output(&olo_armada_proto::job_handle("j0"), "p0", 3, b"s"));
    assert_eq!(host.attaches(2), 2, "a change missing asked nothing");
    wrong.unless(paste_on(), false, "a change missing, Paste on");
    let sent = pasted("echo one", &mut || {
        host.snapshot(1, "p0", "$ ls", 3);
        assert_eq!(job_copy_comes_to(&window, "$ ls"), "$ ls");
    });
    wrong.unless(sent, Vec::new(), "a paste begun with a change missing, answered once whole");

    wrong.unless(paste_on(), true, "whole again, Paste on");
    let to_it = |s: &str| (s.to_owned(), Some("p0".to_owned()));
    wrong.unless(pasted("echo two", &mut || ()), vec![to_it("echo two"), to_it("\r")], "whole again, a paste");
    window.close();
    assert!(wrong.0.is_empty(), "{:#?}", wrong.0);
}
