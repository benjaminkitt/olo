use super::*;

#[path = "../../../../tools/dev/test_child.rs"]
mod bounded_child;
#[path = "../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[test]
fn a_host_reports_lost_handover_records_once_without_account_details() {
    use crate::drain::{Drain, HANDOVER_BYTES};

    let line = r#"{"late":"seen","id":"private-account","at":1,"windows":[]}"#;
    let oversized = json!({"late":"seen","id":"private-account","at":2,"windows":[],"model_cooldown":["x".repeat(HANDOVER_BYTES),300]}).to_string();
    for (full, closed) in [(false, false), (true, false), (false, true)] {
        let old = Drain::default();
        let mut reader = Some(old.finishing().unwrap());
        old.retire();
        if closed {
            drop(reader.take());
        }
        if full {
            assert!(!old.tell(&oversized));
        }
        // Even a later successful write must not hide a lost update.
        assert_eq!(old.tell(line), !closed);
        assert_eq!(old.tell(line), !closed);
        let mut warnings = Vec::new();
        finish_handover(&old, &mut warnings);
        let warnings = String::from_utf8(warnings).unwrap();
        assert_eq!(warnings.lines().count(), usize::from(full || closed), "full={full}, closed={closed}");
        assert!(!warnings.contains("private-account"));
    }

    // An accepted long record goes through the writer thread. It
    // can discover a broken reader after the caller was told yes.
    let old = Drain::default();
    drop(old.finishing().unwrap());
    old.retire();
    let queued = json!({"late":"seen","id":"private-account","at":3,"windows":[],"model_cooldown":["x".repeat(libc::PIPE_BUF),300]}).to_string();
    assert!(old.tell(&queued));
    let mut warnings = Vec::new();
    finish_handover(&old, &mut warnings);
    let warnings = String::from_utf8(warnings).unwrap();
    assert_eq!(warnings.lines().count(), 1, "the queued record never reached a reader");
    assert!(!warnings.contains("private-account"));
}

#[test]
fn a_failed_stop_keeps_the_control_socket_open() {
    // A mistaken exit(0) in the listener must fail this test.
    if std::env::var_os("OLO_TEST_FAILED_STOP").is_none() {
        let home = crate::test_dir::new("stop-");
        test_child::run(
            std::process::Command::new(std::env::current_exe().unwrap()).current_dir(home.path()).env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("OLO_TEST_FAILED_STOP", "1"),
        );
        return;
    }
    let dir = std::env::current_dir().unwrap();
    let blocked = dir.join("vault");
    std::fs::write(&blocked, b"not a directory").unwrap();
    let store = crate::store::Store::with_key(blocked.join("pool.vault"), [7; 32]);
    let shared = Shared::new(Default::default(), Some(store), crate::upstream::Upstreams::fake("http://127.0.0.1:9"), || {});
    shared.set_hosted();
    let path = dir.join("control");
    serve_at(shared.clone(), path.clone()).unwrap();
    let ask = |line: &[u8]| {
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(line).unwrap();
        let answer = read_said(&stream, Duration::from_secs(75)).unwrap();
        serde_json::from_str::<Value>(&answer).unwrap()
    };
    let reply = ask(b"{\"do\":\"stop\"}\n");
    assert!(reply["error"].is_string() && reply["stopping"] != true, "{reply}");
    assert!(!shared.drain.retired());
    assert_eq!(ask(b"{\"do\":\"status\"}\n")["hosted"], true);
}

/// An asking on the control socket is read whole within its time and
/// no longer than one is, never to its end however long it runs, nor
/// waited on however slowly it comes (Astra's second review,
/// 2026-11-28, #43).
#[test]
fn an_asking_is_read_whole_in_its_time_and_no_longer() {
    use std::io::Write as _;
    let (mut a, b) = UnixStream::pair().unwrap();
    a.write_all(b"{\"do\":\"status\"}\nmore").unwrap();
    assert_eq!(read_said(&b, Duration::from_secs(5)).unwrap(), "{\"do\":\"status\"}");
    // Too long: refused once it's past the most, never read to its end.
    let (a, b) = UnixStream::pair().unwrap();
    let writer = std::thread::spawn(move || {
        let mut a = a;
        let chunk = vec![b'x'; 1 << 20];
        while a.write_all(&chunk).is_ok() {}
    });
    assert!(read_said(&b, Duration::from_secs(30)).unwrap_err().contains("longer"));
    drop(b);
    writer.join().unwrap();
    // Slow: given up once its time is out, whatever it still sends.
    let (mut a, b) = UnixStream::pair().unwrap();
    a.write_all(b"{\"do\"").unwrap();
    let started = std::time::Instant::now();
    assert!(read_said(&b, Duration::from_millis(300)).unwrap_err().contains("in time"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn setup_requires_the_same_executable_to_answer_the_ready_check() {
    if std::env::var_os("OLO_TEST_POOL_READY").is_none() {
        let home = crate::test_dir::new("ready-");
        test_child::run(
            std::process::Command::new(std::env::current_exe().unwrap()).current_dir(home.path()).env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("OLO_TEST_POOL_READY", "1"),
        );
        return;
    }
    let path = std::env::current_dir().unwrap().join("s");
    let probe = r#"{"do":"status","if_current":true}"#;
    let check = || ask_at(&path, probe, Duration::from_secs(20));
    let listener = UnixListener::bind(&path).unwrap();
    let peer = std::thread::spawn(move || {
        for reply in [json!({"accounts":[]}), json!({"accounts":[], "executable":[0,0]})] {
            let (mut connection, _) = listener.accept().unwrap();
            assert_eq!(read_said(&connection, Duration::from_secs(20)).unwrap(), probe);
            writeln!(connection, "{reply}").unwrap();
        }
    });
    let replies = [check(), check()];
    peer.join().unwrap();
    assert_eq!(replies, [Ok("{\"current\":false}\n".into()), Ok("{\"current\":false}\n".into())]);
    let shared = Shared::new(Default::default(), None, crate::upstream::Upstreams::fake("http://127.0.0.1:9"), || {});
    shared.set_hosted();
    serve_at(shared, path.clone()).unwrap();
    assert_eq!(check(), Ok("{\"current\":true}\n".into()));
}

#[test]
fn setup_only_a_missing_listener_counts_as_an_absent_pool() {
    // A sibling test can fork with the listener open. Until that child
    // reaches exec, a connection can succeed after the last accept.
    if std::env::var_os("OLO_TEST_POOL_OWNER").is_none() {
        let home = crate::test_dir::new("owner-");
        test_child::run(
            std::process::Command::new(std::env::current_exe().unwrap()).current_dir(home.path()).env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("OLO_TEST_POOL_OWNER", "1"),
        );
        return;
    }
    let path = std::env::current_dir().unwrap().join("s");
    let probe = r#"{"do":"status","if_running":true}"#;
    let check = || ask_at(&path, probe, Duration::from_secs(20));
    assert_eq!(check(), Ok("{\"running\":false}\n".into()));
    let listener = UnixListener::bind(&path).unwrap();
    let peer = std::thread::spawn(move || {
        let (mut connection, _) = listener.accept().unwrap();
        assert_eq!(read_said(&connection, Duration::from_secs(20)).unwrap(), r#"{"do":"status"}"#);
        connection.write_all(b"{\"accounts\":[]}\n").unwrap();
        let (connection, _) = listener.accept().unwrap();
        read_said(&connection, Duration::from_secs(20)).unwrap();
    });
    assert_eq!(check(), Ok("{\"running\":true}\n".into()));
    assert!(check().is_err(), "a closed reply is not proof of absence");
    peer.join().unwrap();
    assert_eq!(check(), Ok("{\"running\":false}\n".into()));
}

#[test]
fn setup_stalled_control_readers_release_both_the_listener_and_worker() {
    use std::{io::Read as _, os::fd::AsRawFd as _, process::Command};
    let current = std::thread::current();
    let test = current.name().unwrap();
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_CTL_REPLY", test, args: &["--exact", test, "--nocapture"] };
    if !invocation.is_child() {
        // Views read local settings. Keep the listening thread and its
        // socket in a process with an empty account and runtime folder.
        let home = crate::test_dir::with_limit("pool-reply-", 100);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.current_dir(home.path()).env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path());
        let mut child = invocation.prepare(&mut command).spawn().unwrap();
        let status = bounded_child::wait(&mut child, Instant::now() + Duration::from_secs(30));
        assert!(status.success(), "private control socket check exited with {status}");
        return;
    }
    let path = std::env::current_dir().unwrap().join("s");
    let mut saved = crate::store::Saved::default();
    saved.accounts.push(Account::new("a".into(), "A".into(), Provider::Claude));
    let shared = Shared::new(saved, None, crate::upstream::Upstreams::fake("http://127.0.0.1:0"), || {});
    listen(shared.clone(), path.clone(), false, Duration::from_millis(300)).unwrap();
    for request in [Ask::Status, Ask::View { running: false }] {
        shared.pool.lock().unwrap().account_mut("a").unwrap().name = "x".repeat(4 << 20);
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).unwrap();
        let mut first = [0];
        stream.read_exact(&mut first).unwrap();
        // Leave the rest unread. The reply cannot fit in the socket.
        let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLHUP, revents: 0 };
        // SAFETY: stream keeps the descriptor open through this poll.
        let closed = unsafe { libc::poll(&mut fd, 1, 3000) };
        assert!(closed == 1 && fd.revents & libc::POLLHUP != 0, "{request:?} was still writing to an abandoned reader");
        shared.pool.lock().unwrap().account_mut("a").unwrap().name = "A".into();
        assert_eq!(ask_at(&path, OWNER_PROBE, Duration::from_secs(3)).as_deref(), Ok("{\"running\":true}\n"));
    }
}

#[test]
fn setup_request_writes_cannot_wait_for_a_fresh_timeout_per_buffer() {
    use std::os::fd::AsRawFd as _;
    let dir = crate::test_dir::new("deadline-");
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let writer = connect_by(&path, Instant::now() + Duration::from_secs(20)).unwrap();
    // SAFETY: writer owns this socket throughout the flag check.
    let flags = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0, "a write can sleep in the kernel past its deadline");
    drop(listener.accept().unwrap());
    drop(writer);

    let drain = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut reader = listener.accept().unwrap().0;
        reader.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut bytes = 0;
        let mut buf = vec![0; 16 << 10];
        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                return bytes;
            }
            bytes += n;
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let size = 4 << 20;
    assert_eq!(ask_at(&path, &"x".repeat(size), Duration::from_millis(200)), Err(LATE.into()));
    let sent = drain.join().unwrap();
    assert!(sent < size, "a slow reader extended the write to {sent} bytes");
}

/// A service that is stuck: its queue of connections full, or an asking
/// longer than its buffer never read. Asking it waited for good, and
/// with it Olo Agent Armada's Set Up and `olo-pool-host ctl`.
#[test]
fn a_service_that_is_stuck_is_given_up_at_the_connection_and_the_asking() {
    use std::os::fd::AsRawFd as _;
    let home = crate::test_dir::new("stuck-");
    let path = home.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let asked = |line: String, within: Duration| {
        let (tx, rx) = std::sync::mpsc::channel();
        let path = path.clone();
        std::thread::spawn(move || tx.send(ask_at(&path, &line, within)));
        rx.recv_timeout(Duration::from_secs(75)).expect("asking a stuck service never ended")
    };
    assert_eq!(asked("x".repeat(4 << 20), Duration::from_millis(200)), Err(LATE.into()), "never read");
    drop(listener.accept().unwrap());
    // (Room for one connection more than none.)
    // SAFETY: the listener's own descriptor.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let _first = UnixStream::connect(&path).unwrap();
    assert_eq!(asked("{}".into(), Duration::from_millis(200)), Err(LATE.into()), "never taken");
    assert_eq!(asked(OWNER_PROBE.into(), Duration::from_millis(200)), Err(LATE.into()), "a full queue still has an owner");
    // One that answers is heard, and one that isn't there is said not to run.
    drop(listener.accept().unwrap());
    let answers = std::thread::spawn(move || {
        let mut taken = listener.accept().unwrap().0;
        assert_eq!(read_said(&taken, Duration::from_secs(75)).unwrap(), "{}");
        taken.write_all(b"{\"ok\":true}\n").unwrap();
    });
    assert_eq!(asked(" {} ".into(), Duration::from_secs(75)), Ok("{\"ok\":true}\n".into()));
    answers.join().unwrap();
    assert!(asked("{}".into(), Duration::from_secs(75)).unwrap_err().contains("isn’t running here"));
}

/// What Rex's installer asks of the program on a host reads as
/// written (the upgrade it asks first, and a stop), and what a
/// desktop's pool from before asks of a host isn't understood: none of
/// it is done, its sign-ins neither handed out nor taken away.
#[test]
fn the_installers_askings_read_and_a_pool_from_befores_dont() {
    assert!(matches!(serde_json::from_str::<Ask>(r#"{"do":"upgrade"}"#), Ok(Ask::Upgrade)));
    assert!(matches!(serde_json::from_str::<Ask>(r#"{"do":"stop"}"#), Ok(Ask::Stop)));
    assert!(matches!(serde_json::from_str::<Ask>(r#"{"do":"view"}"#), Ok(Ask::View { running: false })));
    for from_before in [
        r#"{"do":"carry","carried":{"from":"desk","accounts":[]}}"#,
        r#"{"do":"lend","id":"a","at_least":60}"#,
        r#"{"do":"give_back","id":"a","to":"this computer"}"#,
        r#"{"do":"redeem","provider":"claude","family":"opus","op_id":"op-1","timeout_secs":90}"#,
        r#"{"do":"reboot"}"#,
    ] {
        assert!(serde_json::from_str::<Ask>(from_before).is_err(), "{from_before}");
    }
}
