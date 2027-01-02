use super::*;
use olo_armada_proto::{Principal, account_login::{Kind, Open, HEADER, VERSION}, presence::PresenceVia};
use std::{io::{BufRead, BufReader, Read, Write}, os::unix::net::{UnixListener, UnixStream}, sync::mpsc};
use serde_json::{Value, json};
use crate::agy_auth::HelpStep;
const HANG_GUARD: Duration = Duration::from_secs(75);

fn connect(eng: &Arc<ArmadaEngine>, open: &Open, who: Principal, people: bool, key: Option<&[u8]>) -> UnixStream {
    let (mut app, daemon) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(pool_wait())).unwrap();
    writeln!(app, "{HEADER} {}", serde_json::to_string(open).unwrap()).unwrap();
    if let Some(key) = key {
        Kind::Attach.send(&mut app, key).unwrap();
    } else {
        Kind::Start.send(&mut app, &[]).unwrap();
    }
    let eng = eng.clone();
    std::thread::spawn(move || crate::endpoints::serve_rpc(&eng, daemon, who, people));
    app
}

fn expect(app: &mut UnixStream, expected: Kind) -> zeroize::Zeroizing<Vec<u8>> {
    let (kind, bytes) = Kind::read(app).unwrap();
    assert_eq!(kind, expected);
    bytes
}

fn refused(mut app: UnixStream) {
    let mut byte = [0];
    match app.read(&mut byte) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        _ => panic!("The private stream answered an unauthorized caller"),
    }
}

// What has reached the app so far, read without waiting: only the
// program's output, while `meanwhile`.
fn nothing_but_output(app: &mut UnixStream, meanwhile: &str) {
    app.set_nonblocking(true).unwrap();
    loop {
        match Kind::read(&mut *app) {
            Ok((Kind::Output, _)) => continue,
            Ok((kind, _)) => panic!("{kind:?} reached the app while {meanwhile}"),
            Err(e) => { assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock); break }
        }
    }
    app.set_nonblocking(false).unwrap();
}

// A fifo at `path` that the test holds open. A program waits on it until
// the test lets go, or is gone, and never outlives the test. It opens the
// gate without waiting: for reading and writing first (Linux never waits
// on that), then for reading, and then it lets go of its own writing end.
// (A program that opens the gate after the test let go goes on at once,
// so each one opens it before it leaves its mark, and the test lets go
// only once the mark is there.)
fn held_open(path: &std::path::Path) -> std::fs::File {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `c` is a valid C string for the call's length.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
    std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap()
}

// A daemon whose Account Pool is the test's own socket.
fn private_engine(root: &std::path::Path) -> (Arc<ArmadaEngine>, UnixListener) {
    let (state, home, run) = (root.join("state"), root.join("home"), root.join("run"));
    std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&run).unwrap();
    let socket = root.join("pool.sock");
    let temp = crate::temp::AccountTemp::find(&home, &state, None);
    std::fs::write(root.join("pool-clients.json"), r#"{"accounts_required":true}"#).unwrap();
    let eng = ArmadaEngine::open_with(state, root.join("daemon.sock"), home, "sam".into(), run.clone(), run.join("olo-armada"), temp, crate::pool::PoolAt::Named(socket.clone())).unwrap();
    project(&eng, "site");
    (eng, UnixListener::bind(socket).unwrap())
}

// A person's app. Its ticket opens sign-ins while the app is connected.
fn join_app(eng: &Arc<ArmadaEngine>, user: &UserIdentity, via: PresenceVia) -> (String, mpsc::Receiver<ServerPush>) {
    let (tx, rx) = mpsc::sync_channel(1024);
    let conn = eng.people.join(user.clone(), via, None, false, false, tx, None);
    eng.ports_join(conn, user.handle.clone(), olo_armada_proto::ports::Support { version: 1, ..Default::default() }, via);
    loop {
        if let ServerPush::Ports { ticket, .. } = rx.recv_timeout(pool_wait()).unwrap() {
            return (ticket, rx);
        }
    }
}

#[path = "../../../../../tools/dev/test_invocation.rs"]
mod login_invocation;

const TEST: &str = "engine::tests::login_tests::only_the_person_can_return_to_the_terminal_and_replacement_waits";
const CLIENT: login_invocation::Invocation<'static> = login_invocation::Invocation { marker: "OLO_TEST_LOGIN_CHILD", test: TEST, args: &["--exact", TEST, "--ignored"] };

// The socket belongs to this process. Dropping its connection and losing
// the whole process must be distinguishable. Nothing private goes through
// arguments, environment or files, including during a handoff.
fn local_client() {
    use std::os::fd::AsFd;
    let control = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
    control.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut control = BufReader::new(control);
    let mut app = UnixStream::connect("login.sock").unwrap();
    app.set_read_timeout(Some(HANG_GUARD)).unwrap();
    control.get_mut().write_all(b"+").unwrap();
    let mut header = String::new();
    control.read_line(&mut header).unwrap();
    app.write_all(header.as_bytes()).unwrap();
    Kind::Start.send(&mut app, &[]).unwrap();
    let key = expect(&mut app, Kind::Key);
    expect(&mut app, Kind::Output);
    Kind::Key.send(control.get_mut(), &key).unwrap();
    if control.read_exact(&mut [0]).is_ok() {
        drop(app);
        let _ = control.read_exact(&mut [0]);
    }
}

#[test]
#[ignore = "live: a private sign-in with a stand-in program and a private pool socket"]
fn only_the_person_can_return_to_the_terminal_and_replacement_waits() {
    if CLIENT.is_child() {
        return local_client();
    }
    let Some(root) = isolated_pool("login_tests::only_the_person_can_return_to_the_terminal_and_replacement_waits", &["private"]) else { return };
    let (eng, host) = private_engine(&root);
    let (capture, captured) = mpsc::channel();
    let (reports, reported) = mpsc::channel();
    // (Roster reads the test holds back, every one, until it says.)
    let roster_gate = Arc::new((Mutex::new(false), olo_sync::Condvar::new()));
    let holding = roster_gate.clone();
    let on_login = Arc::new(Mutex::new(None::<mpsc::Sender<bool>>));
    let entered = on_login.clone();
    // (A sign-in the pool holds once the daemon has ended it, until the test
    // says; then whether the daemon was still there when the pool let go.)
    type Held = (mpsc::Receiver<()>, mpsc::Sender<bool>);
    let held_stage = Arc::new(Mutex::new(None::<Held>));
    let hold_reply = Arc::new(Mutex::new(None::<(mpsc::Sender<()>, mpsc::Receiver<()>)>));
    let commit = hold_reply.clone();
    let staged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stage_holding, staging) = (held_stage.clone(), staged.clone());
    let stage = root.join("managed");
    std::thread::spawn(move || {
        let mut watches = Vec::new();
        for mut stream in host.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_err() { continue }
            let request: Value = serde_json::from_str(&line).unwrap();
            if request["do"] == "native_roster" {
                reports.send(request["provider"].as_str().unwrap().to_owned()).unwrap();
                let (closed, opened) = &*holding;
                drop(opened.wait_timeout_while(closed.lock().unwrap(), pool_wait(), |closed| *closed).unwrap());
                writeln!(stream, "{}", json!({"managed":"ok","generation":2,"active":null,"accounts":[]})).unwrap();
            } else if request["do"] == "login" {
                // (As the pool: one sign-in at a time, until its connection closes.)
                if staging.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let _ = stream.write_all(b"N");
                    continue;
                }
                let operation = request["operation"].as_str().unwrap();
                let path = stage.join(request["provider"].as_str().unwrap()).join(format!(".login-{operation}"));
                assert!(!path.exists());
                std::fs::create_dir_all(path.join("tmp")).unwrap();
                stream.write_all(b"O").unwrap();
                if let Some(notify) = entered.lock().unwrap().take() {
                    notify.send(true).unwrap();
                }
                let (capture, staging, held, commit) = (capture.clone(), staging.clone(), stage_holding.clone(), commit.clone());
                std::thread::spawn(move || {
                    let mut cmd = [0];
                    // (What the sign-in came to. The pool lets go of it
                    // before it closes the connection.)
                    let ended = stream.read_exact(&mut cmd).is_err() || cmd[0] == b'X';
                    let outcome = if ended {
                        let hold = held.lock().unwrap().take();
                        if let Some((hold, heard)) = hold {
                            capture.send(0).unwrap();
                            let _ = hold.recv_timeout(pool_wait());
                            let _ = stream.read(&mut cmd);
                            staging.store(false, std::sync::atomic::Ordering::SeqCst);
                            let _ = heard.send(stream.write_all(&[0]).is_ok());
                            return;
                        }
                        0
                    } else {
                        let command = cmd[0];
                        if request["provider"] == "claude" {
                            for (outcome, expected) in [(b'R', b'R'), (b'?', b'Y')] {
                                stream.write_all(&[outcome]).unwrap();
                                stream.read_exact(&mut cmd).unwrap();
                                assert_eq!(cmd[0], expected);
                            }
                        }
                        let wait = commit.lock().unwrap().take();
                        if let Some((committed, release)) = wait {
                            committed.send(()).unwrap();
                            release.recv_timeout(pool_wait()).unwrap();
                        }
                        // (A save the daemon didn't stay to hear answered
                        // shows as `!`.)
                        let heard = stream.write_all(b"A").is_ok() && stream.read_exact(&mut cmd).is_ok() && cmd == *b"D";
                        if heard { command } else { b'!' }
                    };
                    staging.store(false, std::sync::atomic::Ordering::SeqCst);
                    capture.send(outcome).unwrap();
                });
            } else {
                let _ = writeln!(stream, "{}", json!({"version":3,"account_pool_revision":1,"account_pool":{"revision":1,"held":{"claude":"managed","codex":"managed","agy":"managed"}}}));
                if request["do"] == "watch" { watches.push(stream); }
            }
        }
    });
    // (As agy 1.6, whose help lists `--no-browser`: its Add Account runs the plain-line
    // sign-in, and a full-screen `agy` with no arguments would find nothing here.)
    let fake = write_fake_script(&root, "stand-in", r#"#!/bin/sh
set -eu
if [ "$*" = 'login --help' ]; then printf '      --no-browser   Print the sign-in URL\n' >&2; exit 0; fi
test "$PWD" = "$HOME"
test -z "${HTTPS_PROXY:-}${OLO_ARMADA_SOCK:-}${OPENAI_API_KEY:-}"
test "$DBUS_SESSION_BUS_ADDRESS" = unix:path=/dev/null
case "$*" in
    '-c cli_auth_credentials_store="file" login --device-auth') test "$CODEX_HOME" = "$HOME/.codex";;
    'auth login') test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude";;
    'login --no-browser') test -z "${CLAUDE_CONFIG_DIR:-}${CODEX_HOME:-}";;
    *) exit 2;;
esac
printf 'fictional-display\n'
read -r reply
test "$reply" = fictional-input
printf 'finished\n'
"#,
    );
    let mut user = person("ana").user.unwrap();
    // (The uid older apps on this computer send. The daemon reads the real one
    // from the socket.)
    user.auth_level = AuthLevel::LocalPeer { uid: 0 };
    let (ticket, rx) = join_app(&eng, &user, PresenceVia::Local);
    // The same person's app on another computer: its ticket never opens a local sign-in.
    let mut remote = user.clone();
    remote.auth_level = AuthLevel::VerifiedKey { fingerprint: "fictional ana".into() };
    let (far_ticket, _far) = join_app(&eng, &remote, PresenceVia::Ssh);
    for (i, cli) in [CliKind::Codex, CliKind::Claude, CliKind::Antigravity, CliKind::Codex, CliKind::Claude, CliKind::Claude].into_iter().enumerate() {
        eng.agy_auth.override_cli(cli, fake.clone());
        let mut open = Open { program: cli, version: VERSION, user: user.clone(), ticket: ticket.clone() };
        refused(connect(&eng, &open, Principal::Operator, false, None));
        refused(connect(&eng, &Open { program: cli, version: VERSION, user: user.clone(), ticket: far_ticket.clone() }, Principal::Operator, true, None));
        refused(connect(&eng, &open, Principal::Agent { agent_id: "sam".into(), spawn: 1 }, true, None));
        open.version = 0;
        refused(connect(&eng, &open, Principal::Operator, true, None));
        open.version = VERSION;
        open.user.handle = "kim".into();
        refused(connect(&eng, &open, Principal::Operator, true, None));
        open.user = user.clone();
        open.user.auth_level = AuthLevel::ClaimedHandle { handle: "ana".into(), email: String::new() };
        refused(connect(&eng, &open, Principal::Operator, true, None));
        open.user = user.clone();
        let choice = eng.choose_account(cli).unwrap();
        refused(connect(&eng, &open, Principal::Operator, true, None));
        drop(choice);
        // A newer client starts this sign-in. An older one reconnects.
        if i == 5 {
            open.version = 2;
        }
        let mut app = connect(&eng, &open, Principal::Operator, true, None);
        let key = expect(&mut app, Kind::Key);
        assert!(expect(&mut app, Kind::Output).starts_with(b"fictional-display"));
        assert_eq!(reported.try_recv().as_deref(), Ok(cli.as_str()), "staging without verifying ownership");
        refused(connect(&eng, &open, Principal::Operator, true, None));
        assert!(eng.choose_account(cli).is_none(), "a switch overtook sign-in");
        let other = if cli == CliKind::Claude { CliKind::Codex } else { CliKind::Claude };
        assert!(eng.choose_account(other).is_some());
        assert!(eng.replace_after_login(true).is_none());
        let (wake, woken) = mpsc::channel();
        for reading in 0..2 {
            let notify = wake.clone();
            eng.after_private_login(cli, move || notify.send(reading).unwrap());
        }
        assert!(woken.try_recv().is_err());
        refused(connect(&eng, &open, Principal::Operator, true, Some(&key)));
        drop(app);
        until("the first app detached", HANG_GUARD.as_secs(), &|| eng.sign_ins.detached(cli));
        refused(connect(&eng, &open, Principal::Operator, true, Some(&[0;32])));
        refused(connect(&eng, &open, Principal::Agent { agent_id: "sam".into(), spawn: 2 }, false, Some(&key)));
        open.user.handle = "kim".into();
        refused(connect(&eng, &open, Principal::Operator, true, Some(&key)));
        // (A newer app sends its real uid. Holding the reconnect key, it returns
        // to the same sign-in.)
        // SAFETY: getuid has no preconditions.
        open.user.auth_level = AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } };
        open.user.handle = user.handle.clone();
        // The reply must suit the connected client, even after an upgrade.
        open.version = if matches!(i, 2 | 3) { 2 } else { VERSION };
        let mut app = connect(&eng, &open, Principal::Operator, true, Some(&key));
        assert!(expect(&mut app, Kind::Key) == key);
        assert!(expect(&mut app, Kind::Output).starts_with(b"fictional-display"));
        Kind::Size.send(&mut app, &[0,80,0,24]).unwrap();
        assert!(eng.ptys.all().is_empty());
        assert!(eng.ptys.prepare_all_handoffs(&root.join("handoff")).is_empty());
        assert!(captured.try_recv().is_err());
        if i < 2 {
            Kind::Input.send(&mut app, b"fictional-input\n").unwrap();
            if i == 0 { Kind::Close.send(&mut app, &[]).unwrap(); }
            loop {
                let (kind, _) = Kind::read(&mut app).unwrap();
                if kind == Kind::Exited { break }
                assert_eq!(kind, Kind::Output);
            }
            if i == 1 {
                assert!(captured.try_recv().is_err());
                Kind::Close.send(&mut app, &[]).unwrap();
                expect(&mut app, Kind::SaveFailed);
                Kind::Close.send(&mut app, &[]).unwrap();
                Kind::Retry.send(&mut app, &[]).unwrap();
                expect(&mut app, Kind::Standby);
                assert!(woken.try_recv().is_err());
                Kind::Confirm.send(&mut app, &[]).unwrap();
            }
            expect(&mut app, Kind::Added);
            assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), b'C');
        } else {
            match i {
                2 | 5 => eng.stop_private_login(cli),
                3 => eng.sign_ins.expire(cli),
                _ => Kind::Cancel.send(&mut app, &[]).unwrap(),
            }
            let expected: &[u8] = match i {
                2 => &[2],
                3 => &[1],
                _ => &[],
            };
            assert_eq!(expect(&mut app, Kind::NoAccount).as_slice(), expected);
            assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0);
        }
        assert_eq!(woken.recv_timeout(pool_wait()).unwrap(), 1);
        assert!(eng.choose_account(cli).is_some(), "sign-in stranded a switch");
        assert!(woken.try_recv().is_err());
        assert_eq!(reported.try_recv().as_deref(), Ok(cli.as_str()), "quota resumed before reopening the roster");
        assert!(reported.try_recv().is_err());
        until("deferred replacement went ahead", HANG_GUARD.as_secs(), &|| eng.replace_after_login(false).is_some());
        refused(connect(&eng, &open, Principal::Operator, true, Some(&key)));
    }
    // A bridge can forward a complete request but close before the
    // daemon can write its first reply. Only a new sign-in has no key
    // to return with. A failed reattachment must leave the key usable.
    let request = Open { program: CliKind::Codex, version: VERSION, user: user.clone(), ticket: far_ticket };
    let open = Open::forwarded(&serde_json::to_vec(&request).unwrap(), &remote).unwrap();
    let gone = |kind: Kind, bytes: &[u8]| {
        let (mut app, daemon) = UnixStream::pair().unwrap();
        writeln!(app, "{HEADER} {}", serde_json::to_string(&open).unwrap()).unwrap();
        kind.send(&mut app, bytes).unwrap();
        // Keep the request side open. A fully closed socket before
        // dispatch makes the daemon ignore even a complete request.
        app.shutdown(std::net::Shutdown::Read).unwrap();
        let engine = eng.clone();
        let (end, ended) = mpsc::channel();
        std::thread::spawn(move || {
            crate::endpoints::serve_rpc(&engine, daemon, Principal::Operator, true);
            let _ = end.send(());
        });
        ended.recv_timeout(pool_wait().min(Duration::from_secs(5))).expect("the failed reply left the connection open");
    };
    let (tell, action) = mpsc::channel();
    *on_login.lock().unwrap() = Some(tell.clone());
    eng.sign_ins.between_release_and_reply(move || tell.send(false).unwrap());
    gone(Kind::Start, &[]);
    let within = pool_wait().min(Duration::from_secs(5));
    if action.recv_timeout(within).expect("the daemon neither staged nor released the sign-in") {
        eng.stop_private_login(open.program);
        assert!(!action.recv_timeout(within).unwrap());
        panic!("the pool staged a sign-in whose first key could not be sent");
    }
    on_login.lock().unwrap().take();
    assert!(captured.try_recv().is_err());
    let mut app = connect(&eng, &open, Principal::Operator, true, None);
    let key = expect(&mut app, Kind::Key);
    expect(&mut app, Kind::Output);
    drop(app);
    until("the remote app detached", HANG_GUARD.as_secs(), &|| eng.sign_ins.detached(open.program));
    gone(Kind::Attach, &key);
    let mut next = connect(&eng, &open, Principal::Operator, true, Some(&key));
    assert!(expect(&mut next, Kind::Key) == key);
    assert!(expect(&mut next, Kind::Output).starts_with(b"fictional-display"));
    Kind::Cancel.send(&mut next, &[]).unwrap();
    expect(&mut next, Kind::NoAccount);
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0);
    let listener = UnixListener::bind(root.join("login.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    for handoff in [true, false] {
        let open = Open { program: CliKind::Codex, version: 2, user: user.clone(), ticket: ticket.clone() };
        let (mut control, client) = UnixStream::pair().unwrap();
        control.set_read_timeout(Some(pool_wait())).unwrap();
        let mut child = olo_armada_proto::fds::command(std::env::current_exe().unwrap());
        let mut child = CLIENT.prepare(child.current_dir(&root).env_clear().stdin(std::os::fd::OwnedFd::from(client))).spawn().unwrap();
        control.read_exact(&mut [0]).unwrap();
        let (daemon, _) = listener.accept().unwrap();
        daemon.set_nonblocking(false).unwrap();
        let known = crate::endpoints::peer_pidfd(&daemon).is_some() || crate::engine::waits::exit_fd(child.id()).is_some();
        let engine = eng.clone();
        let (done, served) = mpsc::channel();
        std::thread::spawn(move || {
            crate::endpoints::serve_rpc(&engine, daemon, Principal::Operator, true);
            let _ = done.send(());
        });
        writeln!(control, "{HEADER} {}", serde_json::to_string(&open).unwrap()).unwrap();
        let key = expect(&mut control, Kind::Key);
        let reattach = || {
            until("the previous client detached", HANG_GUARD.as_secs(), &|| eng.sign_ins.detached(open.program));
            let mut next = connect(&eng, &open, Principal::Operator, true, Some(&key));
            assert!(expect(&mut next, Kind::Key) == key);
            expect(&mut next, Kind::Output);
            next
        };
        let mut next = handoff.then(|| {
            control.write_all(b"-").unwrap();
            reattach()
        });
        child.kill().unwrap();
        test_child::wait_until(&mut child, std::time::Instant::now() + pool_wait()).expect("the login client did not exit");
        served.recv_timeout(pool_wait()).expect("the old connection did not finish");
        if !known && !handoff && eng.sign_ins.detached(open.program) {
            // The disconnect can precede confirmation that the process exited.
            // The app can still return when neither exit check proves it.
            next = Some(reattach());
        }
        if let Some(mut next) = next {
            Kind::Input.send(&mut next, b"done\n").unwrap();
            loop {
                let (kind, _) = Kind::read(&mut next).unwrap();
                if kind == Kind::Exited {
                    break;
                }
                assert_eq!(kind, Kind::Output);
            }
            Kind::Cancel.send(&mut next, &[]).unwrap();
            expect(&mut next, Kind::NoAccount);
        }
        assert_eq!(captured.recv_timeout(Duration::from_secs(5)).expect("the crashed local client left its sign-in staged"), 0);
        until("the sign-in released the program", HANG_GUARD.as_secs(), &|| eng.choose_account(open.program).is_some());
    }

    // A program removed after Add Account was offered does not create a
    // sign-in session. Only a client that asked for a reason receives one.
    eng.agy_auth.override_cli(CliKind::Claude, root.join("missing-program"));
    let mut missing = Open { program: CliKind::Claude, version: VERSION, user: user.clone(), ticket: ticket.clone() };
    refused(connect(&eng, &missing, Principal::Operator, true, None));
    missing.version = 2;
    let mut reply = connect(&eng, &missing, Principal::Operator, true, None);
    assert_eq!(expect(&mut reply, Kind::NoAccount).as_slice(), &[3]);
    eng.agy_auth.override_cli(CliKind::Claude, fake.clone());
    // (agy in line mode can save its sign-in before it fails. Only an exit
    // with 0 adds it, even with a Close sent before the exit.)
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&root, "refuser", r#"#!/bin/sh
set -eu
if [ "$*" = 'login --help' ]; then printf '      --no-browser   Print the sign-in URL\n' >&2; exit 0; fi
test "$*" = 'login --no-browser'
read -r code
mkdir -p "$HOME/.gemini/antigravity-cli"
printf '{"token":"fictional"}' > "$HOME/.gemini/antigravity-cli/antigravity-oauth-token"
printf 'Error: fictional refusal\n'
test "$code" = good
"#));
    for (code, end) in [("bad", Kind::NoAccount), ("good", Kind::Exited)] {
        let open = Open { program: CliKind::Antigravity, version: VERSION, user: user.clone(), ticket: ticket.clone() };
        let mut app = connect(&eng, &open, Principal::Operator, true, None);
        expect(&mut app, Kind::Key);
        let (wake, woken) = mpsc::channel();
        eng.after_private_login(CliKind::Antigravity, move || wake.send(()).unwrap());
        assert!(eng.replace_after_login(true).is_none());
        // (Once the program is free, before the app hears: the replacement
        // asked for still waits.)
        let (granted, replaced) = mpsc::channel();
        let replacing = eng.clone();
        eng.sign_ins.between_release_and_reply(move || granted.send(replacing.replace_after_login(false).is_some()).unwrap());
        Kind::Input.send(&mut app, format!("{code}\n").as_bytes()).unwrap();
        Kind::Close.send(&mut app, &[]).unwrap();
        let mut printed = Vec::new();
        let kind = loop {
            match Kind::read(&mut app).unwrap() {
                (Kind::Output, bytes) => printed.extend_from_slice(&bytes),
                (kind, _) => break kind,
            }
        };
        assert_eq!(kind, end, "agy's exit after {code}");
        assert!(printed.windows(5).any(|w| w == b"Error"), "agy's error never reached the app");
        if end == Kind::Exited {
            expect(&mut app, Kind::Added);
            assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), b'C');
        } else {
            assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0, "the refused sign-in was kept");
        }
        assert!(!replaced.recv_timeout(pool_wait()).unwrap(), "a replacement went ahead before the app heard the outcome");
        woken.recv_timeout(pool_wait()).unwrap();
        until("the sign-in's replacement went ahead", HANG_GUARD.as_secs(), &|| eng.replace_after_login(false).is_some());
    }
    // Try Again at once: the outcome reaches the app only once the pool has
    // let go of the sign-in (within the deadline and 20 s), and Try Again's
    // reaches agy.
    let agy = Open { program: CliKind::Antigravity, version: VERSION, user: user.clone(), ticket: ticket.clone() };
    let mut app = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut app, Kind::Key);
    let (let_go, hold) = mpsc::channel();
    let (heard, listened) = mpsc::channel();
    *held_stage.lock().unwrap() = Some((hold, heard));
    Kind::Input.send(&mut app, b"bad\n").unwrap();
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0);
    nothing_but_output(&mut app, "the pool still held the sign-in");
    let_go.send(()).unwrap();
    assert!(listened.recv_timeout(pool_wait()).unwrap(), "the daemon left before the pool let go of the sign-in");
    while Kind::read(&mut app).unwrap().0 != Kind::NoAccount {}
    let mut again = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut again, Kind::Key);
    Kind::Input.send(&mut again, b"bad\n").unwrap();
    let mut printed = Vec::new();
    let kind = loop {
        match Kind::read(&mut again).unwrap() {
            (Kind::Output, bytes) => printed.extend_from_slice(&bytes),
            (kind, _) => break kind,
        }
    };
    assert_eq!(kind, Kind::NoAccount);
    assert!(printed.windows(5).any(|w| w == b"Error"), "Try Again's sign-in never reached agy");
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0);
    // And however slow the pool's roster: the program is free for another
    // sign-in first. (Every roster read waits once the sign-in has reached
    // the pool, which is after its own first one: the quota checks read the
    // roster too, when they will.)
    let mut app = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut app, Kind::Key);
    until("the sign-in reached the pool", HANG_GUARD.as_secs(), &|| staged.load(std::sync::atomic::Ordering::SeqCst));
    *roster_gate.0.lock().unwrap() = true;
    while reported.try_recv().is_ok() {}
    Kind::Input.send(&mut app, b"bad\n").unwrap();
    assert_eq!(reported.recv_timeout(pool_wait()).unwrap(), "agy");
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0);
    nothing_but_output(&mut app, "the program was still reserved");
    *roster_gate.0.lock().unwrap() = false;
    roster_gate.1.notify_all();
    expect(&mut app, Kind::NoAccount);
    let mut again = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut again, Kind::Key);
    Kind::Cancel.send(&mut again, &[]).unwrap();
    loop {
        if Kind::read(&mut again).unwrap().0 == Kind::NoAccount { break }
    }
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0);
    // A Cancel while agy's help is slow to answer ends the help, and agy
    // never starts its sign-in. The sign-in ends, and a replacement asked
    // for meanwhile goes ahead, only once the help has exited and been
    // reaped. (The help's own guard outlasts this test's, so only the Cancel
    // ends it. Its gate closes with the test, so the help can't outlive it.)
    eng.agy_auth.set_help_guard(HANG_GUARD * 2, HANG_GUARD * 2);
    let gate = held_open(&root.join("help.gate"));
    let (log, pid) = (root.join("slow-help.log"), root.join("slow-help.pid"));
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&root, "slow-help", r#"#!/bin/sh
d=$(dirname -- "$0")
printf '%s\n' "$*" >> "$d/slow-help.log"
if [ "$*" = 'login --help' ]; then exec 4<>"$d/help.gate" 3<"$d/help.gate" 4>&-; echo $$ > "$d/slow-help.pid.new" && mv "$d/slow-help.pid.new" "$d/slow-help.pid"; exec cat <&3; fi
exit 3
"#));
    let mut app = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut app, Kind::Key);
    assert!(eng.replace_after_login(true).is_none());
    until("agy's help started", HANG_GUARD.as_secs(), &|| pid.exists());
    let help: libc::pid_t = std::fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
    let (reached, ended) = mpsc::channel();
    let (go_on, held) = mpsc::channel::<()>();
    eng.sign_ins.when_help_ended(move || {
        reached.send(()).unwrap();
        let _ = held.recv_timeout(pool_wait());
    });
    Kind::Cancel.send(&mut app, &[]).unwrap();
    ended.recv_timeout(pool_wait()).unwrap();
    // SAFETY: kill with signal 0 only asks whether the process is there.
    assert_eq!(unsafe { libc::kill(help, 0) }, -1, "agy's help was left running or unreaped");
    assert!(captured.try_recv().is_err(), "the sign-in went on before agy's help had ended");
    nothing_but_output(&mut app, "agy's help was ending");
    assert!(eng.replace_after_login(false).is_none(), "a replacement went ahead while agy's help was ending");
    go_on.send(()).unwrap();
    expect(&mut app, Kind::NoAccount);
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0, "the cancelled sign-in was kept");
    until("the replacement went ahead", HANG_GUARD.as_secs(), &|| eng.replace_after_login(false).is_some());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "login --help\n", "a cancelled sign-in started agy");
    drop(gate);
    // Keys typed while agy's help is slow, a message each, reach agy in
    // order once it starts. (The app leaves and attaches again. The daemon
    // answers the attach with the key only after taking the whole burst
    // from its queue, so every key waits for agy.)
    let gate = held_open(&root.join("typed.gate"));
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&root, "typed", r#"#!/bin/sh
d=$(dirname -- "$0")
if [ "$*" = 'login --help' ]; then exec 4<>"$d/typed.gate" 3<"$d/typed.gate" 4>&-; : > "$d/typed.opened"; cat <&3 >/dev/null; printf '      --no-browser   Print the sign-in URL\n' >&2; exit 0; fi
test "$*" = 'login --no-browser'
read -r line
printf 'heard %s\n' "$line"
"#));
    let mut app = connect(&eng, &agy, Principal::Operator, true, None);
    let key = expect(&mut app, Kind::Key);
    until("agy's help started", HANG_GUARD.as_secs(), &|| root.join("typed.opened").exists());
    for key in b"fictional-line-of-input\n" {
        Kind::Input.send(&mut app, &[*key]).unwrap();
    }
    drop(app);
    let until_detached = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !eng.sign_ins.detached(CliKind::Antigravity) {
        assert!(eng.sign_ins.active(CliKind::Antigravity), "the burst ended the sign-in");
        assert!(std::time::Instant::now() < until_detached, "the burst prevented detaching");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut app = connect(&eng, &agy, Principal::Operator, true, Some(&key));
    app.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    assert!(expect(&mut app, Kind::Key) == key);
    drop(gate);
    let mut printed = Vec::new();
    let expected = b"heard fictional-line-of-input";
    while !printed.windows(expected.len()).any(|w| w == expected) {
        match Kind::read(&mut app).unwrap() {
            (Kind::Output, bytes) => printed.extend_from_slice(&bytes),
            (kind, _) => panic!("{kind:?} before agy heard the whole line: {}", String::from_utf8_lossy(&printed)),
        }
    }
    Kind::Cancel.send(&mut app, &[]).unwrap();
    while Kind::read(&mut app).unwrap().0 != Kind::NoAccount {}
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0);
    // A Cancel once agy's help has run out of time to answer, while it is
    // being reaped: the sign-in, and a replacement asked for meanwhile,
    // wait for the reap. (The help answers at once, but the test holds its
    // reaper. Its time to answer is none, and its time to be reaped outlasts
    // the test.)
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&root, "quick-help", r#"#!/bin/sh
if [ "$*" = 'login --help' ]; then printf '      --no-browser   Print the sign-in URL\n' >&2; exit 0; fi
exit 3
"#));
    eng.agy_auth.set_help_guard(Duration::ZERO, HANG_GUARD * 2);
    let (step, steps) = mpsc::channel();
    let (reap, reaping) = mpsc::channel::<()>();
    let (seen, reaping) = (step.clone(), Mutex::new(reaping));
    eng.agy_auth.watch_help(Some(Arc::new(move |at| {
        let _ = seen.send(Some(at));
        if at == HelpStep::BeforeReap {
            let _ = reaping.lock().unwrap().recv_timeout(pool_wait());
        }
    })));
    eng.sign_ins.when_help_ended(move || step.send(None).unwrap());
    let mut app = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut app, Kind::Key);
    assert!(eng.replace_after_login(true).is_none());
    let mut first = [steps.recv_timeout(pool_wait()).unwrap(), steps.recv_timeout(pool_wait()).unwrap()];
    first.sort();
    assert_eq!(first, [Some(HelpStep::GuardRanOut), Some(HelpStep::BeforeReap)]);
    Kind::Cancel.send(&mut app, &[]).unwrap();
    assert_eq!(steps.recv_timeout(pool_wait()).unwrap(), Some(HelpStep::HaltIgnored), "a Cancel ended the wait for agy's help to be reaped");
    assert!(captured.try_recv().is_err(), "the sign-in went on before agy's help was reaped");
    nothing_but_output(&mut app, "agy's help was being reaped");
    assert!(eng.replace_after_login(false).is_none(), "a replacement went ahead before agy's help was reaped");
    reap.send(()).unwrap();
    assert_eq!(steps.recv_timeout(pool_wait()).unwrap(), None);
    expect(&mut app, Kind::NoAccount);
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0, "the cancelled sign-in was kept");
    until("the replacement went ahead", HANG_GUARD.as_secs(), &|| eng.replace_after_login(false).is_some());
    eng.agy_auth.watch_help(None);
    eng.agy_auth.set_help_guard(HANG_GUARD * 2, HANG_GUARD * 2);
    // A Cancel or a hard stop while agy runs: agy has ended, and been
    // reaped, by the time the pool hears the sign-in end.
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&root, "waiting", r#"#!/bin/sh
d=$(dirname -- "$0")
if [ "$*" = 'login --help' ]; then printf '      --no-browser   Print the sign-in URL\n' >&2; exit 0; fi
echo $$ > "$d/waiting.pid.new" && mv "$d/waiting.pid.new" "$d/waiting.pid"
read -r code
"#));
    let started = root.join("waiting.pid");
    for stop in [false, true] {
        let _ = std::fs::remove_file(&started);
        let mut app = connect(&eng, &agy, Principal::Operator, true, None);
        expect(&mut app, Kind::Key);
        until("agy started", HANG_GUARD.as_secs(), &|| started.exists());
        let program: libc::pid_t = std::fs::read_to_string(&started).unwrap().trim().parse().unwrap();
        let (let_go, hold) = mpsc::channel();
        let (heard, listened) = mpsc::channel();
        *held_stage.lock().unwrap() = Some((hold, heard));
        if stop {
            eng.stop_private_login(CliKind::Antigravity)
        } else {
            Kind::Cancel.send(&mut app, &[]).unwrap()
        }
        assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0, "the ended sign-in was kept");
        // SAFETY: kill with signal 0 only asks whether the process is there.
        assert_eq!(unsafe { libc::kill(program, 0) }, -1, "agy ran on, or was unreaped, when the pool heard the sign-in end (a stop: {stop})");
        let_go.send(()).unwrap();
        listened.recv_timeout(pool_wait()).unwrap();
        while Kind::read(&mut app).unwrap().0 != Kind::NoAccount {}
    }
    // A hard stop just before the worker asks the pool to save: the pool
    // hears no save.
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&root, "saves", r#"#!/bin/sh
if [ "$*" = 'login --help' ]; then printf '      --no-browser   Print the sign-in URL\n' >&2; exit 0; fi
exit 0
"#));
    let mut app = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut app, Kind::Key);
    while Kind::read(&mut app).unwrap().0 != Kind::Exited {}
    let (reached, saving) = mpsc::channel();
    let (go_on, hold) = mpsc::channel::<()>();
    eng.sign_ins.before_save(move || {
        reached.send(()).unwrap();
        let _ = hold.recv_timeout(pool_wait());
    });
    Kind::Close.send(&mut app, &[]).unwrap();
    saving.recv_timeout(pool_wait()).unwrap();
    eng.stop_private_login(CliKind::Antigravity);
    go_on.send(()).unwrap();
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), 0, "the worker asked the pool to save after the stop");
    while Kind::read(&mut app).unwrap().0 != Kind::NoAccount {}

    // The pool has committed the account. A hard stop before its reply
    // must still let the app hear Added and the pool discard its receipt.
    let mut app = connect(&eng, &agy, Principal::Operator, true, None);
    expect(&mut app, Kind::Key);
    while Kind::read(&mut app).unwrap().0 != Kind::Exited {}
    let (committed, saved) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    *hold_reply.lock().unwrap() = Some((committed, wait));
    Kind::Close.send(&mut app, &[]).unwrap();
    saved.recv_timeout(pool_wait()).unwrap();
    eng.stop_private_login(CliKind::Antigravity);
    release.send(()).unwrap();
    expect(&mut app, Kind::Added);
    assert_eq!(captured.recv_timeout(pool_wait()).unwrap(), b'C', "the daemon missed the pool's receipt");

    let safe = |bytes: &[u8]| {
        for marker in [b"fictional-display".as_slice(), b"fictional-input"] {
            assert!(!bytes.windows(marker.len()).any(|w| w == marker), "private sign-in escaped");
        }
    };
    for push in rx.try_iter() {
        safe(&serde_json::to_vec(&push).unwrap());
    }
    for req in
        [Request::DaemonStatus, Request::ActivityList { tree_id: "site".into(), kinds: vec![], archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false }]
    {
        let reply = ask(&eng, &person("ana"), req);
        assert!(reply.ok);
        safe(&serde_json::to_vec(&reply).unwrap());
    }
    let mut dirs = vec![root.join("state")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let ty = entry.file_type().unwrap();
            if ty.is_dir() { dirs.push(entry.path()); }
            if ty.is_file() { safe(&std::fs::read(entry.path()).unwrap()); }
        }
    }
}

// What the daemon logs, an event to a line.
#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<String>>>);

struct Line(String);

impl tracing::field::Visit for Line {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{field}={value:?} "));
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

// A person's sign-ins to Claude Code. The Account Pool is the test's: it gives each sign-in
// one answer at once and one to its save. After a question it says what it heard, or nothing
// once the daemon has left.
struct SignIns {
    eng: Arc<ArmadaEngine>,
    user: UserIdentity,
    ticket: String,
    answer: mpsc::Sender<(&'static str, &'static str)>,
    heard: mpsc::Receiver<Option<u8>>,
    _pushes: mpsc::Receiver<ServerPush>,
}

impl SignIns {
    fn new(root: &std::path::Path) -> Self {
        let (eng, host) = private_engine(root);
        let (answer, answers) = mpsc::channel::<(&str, &str)>();
        let (hear, heard) = mpsc::channel();
        let managed = root.join("managed/claude");
        std::thread::spawn(move || {
            let mut watches = Vec::new();
            for mut stream in host.incoming().flatten() {
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                match request["do"].as_str().unwrap() {
                    "native_roster" => writeln!(stream, "{}", json!({"managed":"ok","generation":2,"active":null,"accounts":[]})).unwrap(),
                    "login" => {
                        let (open, save) = answers.recv().unwrap();
                        std::fs::create_dir_all(managed.join(format!(".login-{}", request["operation"].as_str().unwrap())).join("tmp")).unwrap();
                        let hear = hear.clone();
                        std::thread::spawn(move || {
                            let mut command = [0];
                            stream.write_all(open.as_bytes()).unwrap();
                            if open == "O" && stream.read_exact(&mut command).is_ok() && command == *b"C" {
                                stream.write_all(save.as_bytes()).unwrap();
                            }
                            if save.ends_with('?') {
                                let said = stream.read_exact(&mut command).is_ok().then_some(command[0]);
                                let _ = stream.write_all(b"A").and_then(|()| stream.read_exact(&mut command));
                                hear.send(said).unwrap();
                            }
                        });
                    }
                    what => {
                        let _ = writeln!(stream, "{}", json!({"version":3,"account_pool_revision":1,"account_pool":{"revision":1,"held":{"claude":"managed"}}}));
                        if what == "watch" {
                            watches.push(stream);
                        }
                    }
                }
            }
        });
        let client = "#!/bin/sh\nprintf 'fictional sign-in page\\n'\nread -r end\ntest \"$end\" = well\n";
        eng.agy_auth.override_cli(CliKind::Claude, write_fake_script(root, "stand-in", client));
        let mut user = person("ana").user.unwrap();
        user.auth_level = AuthLevel::LocalPeer { uid: 0 };
        let (ticket, _pushes) = join_app(&eng, &user, PresenceVia::Local);
        Self { eng, user, ticket, answer, heard, _pushes }
    }

    fn connect(&self, version: u8) -> UnixStream {
        connect(&self.eng, &Open { program: CliKind::Claude, version, user: self.user.clone(), ticket: self.ticket.clone() }, Principal::Operator, true, None)
    }

    fn start(&self, version: u8, answers: (&'static str, &'static str)) -> UnixStream {
        self.answer.send(answers).unwrap();
        self.connect(version)
    }
}

/// The app and a host's daemon and pool can be of different releases. Only when all of them
/// know the question is an active account's sign-in replaced. Else the person reads that the
/// account is active already, as before. A replaced sign-in reads as one in the app and in
/// Activity. (Fault: both said “Account added.”)
#[test]
#[ignore = "live: a second sign-in to an account, from a private pool socket to the app"]
fn a_second_sign_in_to_an_account_replaces_the_first_where_the_app_can_ask() {
    let Some(root) = isolated_pool("login_tests::a_second_sign_in_to_an_account_replaces_the_first_where_the_app_can_ask", &["private"]) else { return };
    let host = SignIns::new(&root);
    host.eng.db.upsert_agent(&AgentManifest::minimal("site", "lead", CliKind::Claude, root.to_string_lossy())).unwrap();
    let news = || -> Vec<_> {
        let events = host.eng.db.list_events_since("site", 0, &[EventKind::DaemonNotice], 100).unwrap();
        events.into_iter().filter(|ev| ev.payload["account_operation"].is_string()).map(|ev| (ev.summary, ev.payload["account_step"].clone())).collect()
    };
    for (n, (version, save, shown, end)) in [
        (3, "=?", Kind::Renew, Some(Kind::Replaced)),
        (3, "?", Kind::Standby, Some(Kind::Replaced)),
        // (An app of v2027.01.01 knows one word for both outcomes.)
        (2, "?", Kind::Standby, Some(Kind::Added)),
        (2, "=?", Kind::AlreadyActive, None),
        // (A pool of v2027.01.01 closes the socket after its answer.)
        (3, "=", Kind::AlreadyActive, None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut app = host.start(version, ("O", save));
        expect(&mut app, Kind::Key);
        Kind::Input.send(&mut app, b"well\n").unwrap();
        Kind::Close.send(&mut app, &[]).unwrap();
        let met = loop {
            match Kind::read(&mut app).unwrap().0 {
                Kind::Output | Kind::Exited => {}
                kind => break kind,
            }
        };
        assert_eq!(met, shown, "{save} for an app of version {version}");
        if let Some(end) = end {
            Kind::Confirm.send(&mut app, &[]).unwrap();
            expect(&mut app, end);
        }
        if save.ends_with('?') {
            assert_eq!(host.heard.recv_timeout(pool_wait()).unwrap(), end.map(|_| b'Y'), "{save} for an app of version {version}");
        }
        until("the project's Activity has the outcome", HANG_GUARD.as_secs(), &|| news().len() > n);
        let told = match end {
            Some(_) => ("claude · Saved sign-in replaced.".to_owned(), json!({"step":"added","replaced":true})),
            None => ("claude · No account added.".to_owned(), json!({"step":"not_added"})),
        };
        assert_eq!(news()[n], told, "{save} for an app of version {version}");
    }
}

#[test]
#[ignore = "live: each reason for no account, from a private pool socket to the log and the app"]
fn an_app_hears_why_its_sign_in_added_no_account() {
    use olo_armada_proto::account_login::Failure::{self, *};
    let Some(root) = isolated_pool("login_tests::an_app_hears_why_its_sign_in_added_no_account", &["private"]) else { return };
    let log = Log::default();
    tracing::subscriber::set_global_default(log.clone()).unwrap();
    let host = SignIns::new(&root);
    // What the pool answers at once and to the save, and how the program ends.
    for (open, save, end, why) in [
        ("O", "Nm", "well", Some(NoSignIn)),
        ("O", "Nm", "badly", Some(Unfinished)),
        ("O", "Nu", "well", Some(Unreadable)),
        ("O", "Nn", "well", Some(Unnamed)),
        ("O", "Nx", "well", Some(Mixed)),
        ("O", "Nk", "well", Some(OtherKind)),
        ("O", "Nt", "well", Some(InTokenManager)),
        ("O", "Nc", "well", Some(Changed)),
        // The pool stops before it answers.
        ("O", "", "well", Some(NoAnswer)),
        // An older pool gives no reason, and a later one could give another.
        ("O", "N", "well", None),
        ("O", "N~", "well", None),
        ("Nb", "", "", Some(Busy)),
        ("Nf", "", "", Some(NotReady)),
        // The pool doesn't manage the program now.
        (r#"{"managed":"incomplete"}"#, "", "", Some(NotReady)),
    ] {
        for version in 1..=3 {
            let case = format!("{open} {save} {end} to an app of version {version}");
            let mut app = host.start(version, (open, save));
            expect(&mut app, Kind::Key);
            if open == "O" {
                Kind::Input.send(&mut app, format!("{end}\n").as_bytes()).unwrap();
                Kind::Close.send(&mut app, &[]).unwrap();
            }
            let heard = loop {
                match Kind::read(&mut app).unwrap() {
                    (Kind::Output | Kind::Exited, _) => {}
                    (Kind::NoAccount, why) => break why,
                    (kind, _) => panic!("{kind:?} after {case}"),
                }
            };
            // v2027.01.01 speaks version 2, knows three reasons and takes
            // any other for a lost connection.
            let told = match (version, why) {
                (3, Some(why)) => vec![why as u8],
                (2, Some(NotReady)) => vec![CouldNotStart as u8],
                _ => vec![],
            };
            assert_eq!(*heard, told, "{case}");
            let lines = std::mem::take(&mut *log.0.lock().unwrap());
            assert!(!lines.iter().any(|line| line.contains("fictional")), "the sign-in's terminal reached the log");
            let named = |why: Failure| lines.iter().any(|line| line.contains("claude") && line.contains(&format!("{why:?}")));
            assert!(why.is_none_or(named), "the log gives no reason after {case}");
        }
    }
    // A second sign-in to the same program. An older app shows its own words
    // for a stream that ends before the first key.
    let mut first = host.start(3, ("O", ""));
    expect(&mut first, Kind::Key);
    refused(host.connect(1));
    refused(host.connect(2));
    assert_eq!(expect(&mut host.connect(3), Kind::NoAccount).as_slice(), &[Busy as u8]);
    Kind::Cancel.send(&mut first, &[]).unwrap();
    while Kind::read(&mut first).unwrap().0 != Kind::NoAccount {}
}

/// A sign-in can renew the active account or make another generation active. The next start
/// uses what is active then, and where the pool can't say so at once, asks it again. (Each of
/// these left every start of the program refused until the daemon restarted.)
#[test]
#[ignore = "live: a private account host and a stand-in Claude terminal"]
fn a_start_after_a_sign_in_uses_the_account_active_then() {
    let Some(root) = isolated_pool("login_tests::a_start_after_a_sign_in_uses_the_account_active_then", &["generation", "sign_in", "missing"]) else { return };
    let mode = std::env::var("OLO_TEST_POOL_HOST").unwrap();
    let cli = CliKind::Claude;
    let (eng, managed, saved) = managed_engine(&root, cli);
    let program = "#!/bin/sh\nprintf %s \"$CLAUDE_CONFIG_DIR\" > started.part\nmv started.part started\nexec cat\n";
    eng.agy_auth.override_cli(cli, write_fake_script(&root, "claude", program));
    let manifest = AgentManifest::minimal("t", "kim", cli, root.to_string_lossy());
    assert!(ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest, start_now: false }).ok);
    let runs_in = |folder: &std::path::Path| {
        let (tree_id, handle) = ("t".to_owned(), "kim".to_owned());
        let reply = ask(&eng, &CallerContext::operator(), Request::AgentStart { tree_id: tree_id.clone(), handle: handle.clone() });
        assert!(reply.ok, "{mode}: {:?}", reply.error);
        let started = root.join("started");
        until("the stand-in's account folder", 10, &|| started.exists());
        assert_eq!(std::fs::read_to_string(&started).unwrap(), folder.to_str().unwrap());
        std::fs::remove_file(&started).unwrap();
        assert!(ask(&eng, &CallerContext::operator(), Request::AgentStop { tree_id, handle, tree_subtree: false }).ok);
        saved.recv_timeout(pool_wait()).unwrap();
    };
    runs_in(&managed);
    let mut active = json!({"managed":"ok","generation":4,"active":"000000000000000a","accounts":[{"id":"000000000000000a","revision":3,"sign_in":2}]});
    let mut folder = managed.clone();
    match mode.as_str() {
        "generation" => {
            active["generation"] = json!(5);
            folder.set_file_name("5-000000000000000a");
            std::fs::create_dir(&folder).unwrap();
        }
        "sign_in" => active["accounts"][0]["sign_in"] = json!(3),
        _ => {}
    }
    std::fs::write(root.join("roster.json"), active.to_string()).unwrap();
    eng.login_finished(cli, (mode != "missing").then(|| eng.pool.roster(cli).unwrap()));
    runs_in(&folder);
}

#[test]
#[ignore = "live: a private reset and subtree deadline while the person is signing in"]
fn signing_in_defers_recovery_but_keeps_the_original_child_deadline() {
    use crate::db::{handoff::{Change, Run}, quota::{Account, Action, Clock, Period, Sample, Source}};
    let Some(root) = isolated_pool("login_tests::signing_in_defers_recovery_but_keeps_the_original_child_deadline", &["private"]) else { return };
    let cli = CliKind::Codex;
    let (eng, _, _) = managed_engine(&root, cli);
    eng.hold_clock();
    let db = &eng.db;
    let lead = db.upsert_agent(&AgentManifest::minimal("t", "lead", cli, root.to_string_lossy())).unwrap();
    db.upsert_tree(&serde_json::from_value(json!({
        "tree_id":"other", "name":"Library", "root_cwd":root
    })).unwrap()).unwrap();
    eng.agy_auth.override_cli(CliKind::Pi, write_fake_script(&root, "pi", "#!/bin/sh\nexec /bin/cat\n"));
    let start = |tree: &str, handle: &str, parent: Option<&str>| {
        let mut manifest = AgentManifest::minimal(tree, handle, CliKind::Pi, root.to_string_lossy());
        manifest.parent_handle = parent.map(str::to_owned);
        let reply = ask(&eng, &CallerContext::operator(), Request::AgentUpsert { manifest, start_now: true });
        assert!(reply.ok, "{:?}", reply.error);
        eng.ptys.get(tree, handle).unwrap()
    };
    let api = start("t", "api", Some("lead"));
    let qa = start("t", "qa", Some("api"));
    let other = start("other", "api", None);
    eng.jobs.configure_slot("proof", 1);
    let job = ask(&eng, &agent_caller(&eng, "t", "qa"), Request::JobRun {
        tree_id: "t".into(), name: "verify".into(), command: vec!["/bin/sleep".into(), "600".into()],
        cwd: root.to_string_lossy().into_owned(), lock_name: Some("docs".into()), slot_name: Some("proof".into()),
        output_path: None, retry_on_capacity: true, quiet: true, no_tty: true,
    });
    let Some(ResponseData::Job(job)) = job.data else { panic!("job failed: {:?}", job.error) };
    let running = || db.get_job(&job.job_id).unwrap().unwrap().status == olo_armada_proto::JobStatus::Running;
    until("the grandchild took the slot", 15, &running);
    let owner = Account { program: cli, id: "000000000000000a", generation: 4, sign_in: 2 };
    let run = Run { agent: lead.agent_id.clone(), tree: "t".into(), session: "old".into(), spawn: 7, cwd: lead.manifest.cwd.clone() };
    let now = eng.clock_ms();
    let mut change = Change::begin(db, owner, vec![run.clone()], vec![], now, Action::Stop).unwrap();
    assert!(change.claim_stop(db, &run, now).unwrap());
    change.exited(db, &run).unwrap();
    change.synced(db, &run, Some("saved.txt".into())).unwrap();
    let reading = |remaining| {
        let now = eng.clock_ms();
        let clock = Clock { now, since: now - 60_000 };
        owner.observe(db, clock, &["codex"], vec![Sample { period: Period::Week, remaining, source: Source::Native, observed: now, bucket: "codex".into(), spawn: 0, reset: None }], false).unwrap();
        clock
    };
    change.choose(db, &eng.pool.roster(cli).unwrap().accounts, &["codex".into()], reading(0.)).unwrap();
    change.drain_children(db, now, |tree, handle| eng.ptys.get(tree, handle).map(|p| (p.run, p.pty_id.clone()))).unwrap();
    let requests = |tree, handle| {
        db.list_inbox(tree, handle, false)
            .unwrap()
            .into_iter()
            .filter(|m| m.body == "Please wrap up your work and jobs now, write a handoff in this conversation, run `oa ack-drain`, and pause work.")
            .count()
    };
    assert_eq!((requests("t", "api"), requests("t", "qa"), requests("other", "api")), (1, 1, 0));
    let deadline = now + 600_000;
    assert_eq!(change.stop_due(), Some(deadline));
    drop(change);
    let saved = || Change::resume_saved(db, cli).unwrap().unwrap();
    eng.with_busy_login(cli, person("ana").user.unwrap(), |_, _| {
        // Start a new worker from the saved journal with one millisecond left.
        eng.turn_clock(599_999);
        // SAFETY: this cold start passes no descriptors or update plan.
        unsafe { eng.take_account_runs(None, &[]) };
        eng.take_up_accounts();
        reading(80.);
        eng.account_roster_changed();
        assert!(eng.before_restart(&lead).is_err());
        assert_eq!(saved().stop_due(), Some(deadline));
        assert!(running() && api.is_alive() && qa.is_alive());
        eng.turn_clock(1);
        eng.account_roster_changed();
        until("original subtree deadline", 10, &|| saved().stop_due().is_none());
        assert!(!saved().installed());
        assert!(!api.is_alive() && !qa.is_alive() && other.is_alive());
        assert_eq!(eng.jobs.wait_job(&job.job_id, 10).unwrap().status, olo_armada_proto::JobStatus::Cancelled);
        assert!(eng.jobs.list_slots().iter().find(|s| s.name == "proof").unwrap().held_by.is_empty());
        assert!(db.list_inbox("other", "api", false).unwrap().is_empty());
        // Let the account worker handle both the roster and any selection
        // it requested while the sign-in still owes the app its reply.
        let waiting = eng.clone();
        eng.sign_ins.between_release_and_reply(move || {
            let stop = crate::pool::managed::Cancel::new().unwrap();
            assert_eq!(waiting.wait_mode_writer(cli, &stop), Err(crate::pool::managed::State::Busy));
            assert!(!Change::resume_saved(&waiting.db, cli).unwrap().unwrap().installed(), "recovered before the sign-in reply");
        });
    });
    // The two worker replies cover any selection queued by the sign-in
    // finishing. No later quota reading or clock tick should be necessary.
    let stop = crate::pool::managed::Cancel::new().unwrap();
    let ready = eng.wait_mode_writer(cli, &stop);
    assert!(saved().installed(), "the sign-in reply lost the quota recovery wake: {ready:?}");
    let reply = ask(&eng, &CallerContext::operator(), Request::AgentStop { tree_id: "other".into(), handle: "api".into(), tree_subtree: false });
    assert!(reply.ok, "{:?}", reply.error);
}
