//! Test the Wayland and IPC sockets with disposable listeners. Both the
//! server and the proxy answer with the PID that accepted a connection.
use super::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    process::Stdio,
};

const LISTENER: &str = r#"#!/usr/bin/python3 -I
import os, select, socket
listeners = [socket.socket(fileno=int(os.environ[key])) for key in
             ("OLO_WAYLAND_FD", "OLO_WAYLAND_PROXY_FD", "OLO_IPC_FD") if key in os.environ]
peers = listeners.copy()
while True:
    ready, _, _ = select.select(peers, [], [], 12)
    if not ready:
        break
    for peer in ready:
        if peer in listeners:
            peers.append(peer.accept()[0])
            continue
        request = peer.recv(1)
        if request == b'{':
            while peer.recv(1) not in (b'\n',b''):
                pass
            peer.sendall(b'{"type":"pong"}\n')
            continue
        if request == b'x':
            raise SystemExit(0)
        if request == b'q':
            # Hold this proxy inside a client request during handoff.
            peer.sendall(b'q')
            peer.settimeout(8)
            peer.recv(1)
            peer.settimeout(None)
            continue
        if request:
            peer.sendall(os.getpid().to_bytes(4, "little"))
        else:
            peers.remove(peer)
            peer.close()
"#;

fn program(name: &str) {
    fs::write(name, LISTENER).unwrap();
    fs::set_permissions(name, fs::Permissions::from_mode(0o700)).unwrap();
}

fn private(test: impl FnOnce(&mut Session)) {
    private_session(None, test);
}

fn private_session(screen: Option<&str>, test: impl FnOnce(&mut Session)) {
    const CASE: &str = "OLO_TEST_PROXY_LISTENERS";
    const PREFIX: &str = "proxy-";
    let vars = |root: &Path| -> BTreeMap<OsString, OsString> {
        [CASE, "PATH", "HOME", "TMPDIR", "XDG_RUNTIME_DIR"]
            .into_iter()
            .map(|v| (v.into(), root.into()))
            .chain([("OLO_REALTIME".into(), "0".into())])
            .chain(screen.map(|name| ("OLO_SCREEN".into(), name.into())))
            .collect()
    };
    if std::env::var_os(CASE).is_none() {
        let scratch = test_dir::with_limit(PREFIX, 75);
        let root = scratch.path().canonicalize().unwrap();
        let exe = root.join("olo-session");
        fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let child = spawn_just_copied(
            Command::new(exe)
                .env_clear()
                .envs(vars(&root))
                .current_dir(&root)
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        children_tests::passed(child).unwrap();
        return;
    }
    let root = std::env::current_dir().unwrap();
    assert!(children_tests::started_here(PREFIX, &vars(&root)));
    assert_eq!(exe(), root.join("olo-session"));
    program("olo-app-server");
    let mut s = service_restart_tests::with_service(&root, Child::started(vec!["unused".into()], 0));
    s.display = "wayland".into();
    s.no_proxy = false;
    s.binary = own_binary();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&mut s)));
    let left = s.end_programs(Duration::from_secs(2), Duration::from_secs(2));
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
    assert!(left.is_empty());
}

fn connect(s: &Session) -> UnixStream {
    UnixStream::connect(s.wayland_path()).unwrap()
}

fn answer(mut client: &UnixStream) -> i32 {
    client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    client.write_all(b"?").unwrap();
    let mut pid = [0; 4];
    client.read_exact(&mut pid).expect("the display accepted a connection but nobody answered");
    i32::from_le_bytes(pid)
}

fn stop_proxy(s: &mut Session) {
    let mut client = connect(s);
    let old = answer(&client);
    assert_ne!(old, s.server.pid);
    client.write_all(b"x").unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while s.proxy.as_ref().is_some_and(|p| p.2.pid == old) {
        assert!(Instant::now() < deadline, "the test proxy did not exit");
        s.reap_matching(old);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn an_agent_screen_answers_waiting_clients_after_a_failed_server_launch() {
    private_session(Some("private"), |s| {
        s.backend = vec!["--headless".into(), "1280x800".into()];
        s.no_proxy = true;
        fs::rename("lock", "wayland.lock").unwrap();
        s.own_files();
        s.start_server();
        let old = answer(&connect(s));

        fs::set_permissions("olo-app-server", fs::Permissions::from_mode(0o600)).unwrap();
        s.reload();
        let waiting = UnixStream::connect(&s.ipc_path).unwrap();
        // Several child notifications can arrive before the executable
        // is available. They must not spend every retry at once.
        let now = Instant::now();
        for _ in 0..=CRASH_LIMIT {
            s.check_server_at(now).unwrap();
        }
        let pending = &s.services()[0];
        assert!(pending.window_server && pending.retry_pending);
        assert_eq!(pending.restarts, 0);

        // The IPC client stays queued while the public display name is lost.
        fs::remove_file(s.wayland_path()).unwrap();
        fs::set_permissions("olo-app-server", fs::Permissions::from_mode(0o700)).unwrap();
        s.check_server_at(now + SERVER_RETRY).unwrap();

        let replacement = answer(&waiting);
        assert_ne!(replacement, old);
        assert_eq!(answer(&connect(s)), replacement);
        let running = &s.services()[0];
        assert!(!running.retry_pending);
        assert_eq!(running.pid, replacement);
        assert_eq!(running.restarts, 1);

        // The same applies when IPC is lost and a display client is waiting.
        fs::set_permissions("olo-app-server", fs::Permissions::from_mode(0o600)).unwrap();
        s.reload();
        let display = connect(s);
        fs::remove_file(&s.ipc_path).unwrap();
        fs::set_permissions("olo-app-server", fs::Permissions::from_mode(0o700)).unwrap();
        s.check_server_at(Instant::now() + SERVER_RETRY).unwrap();
        assert_eq!(answer(&display), s.server.pid);
        assert_eq!(answer(&UnixStream::connect(&s.ipc_path).unwrap()), s.server.pid);
    });
}

#[test]
fn an_agent_screen_refuses_a_retry_on_a_replacement_listener_or_lock() {
    private_session(Some("private"), |s| {
        s.backend = vec!["--headless".into(), "1280x800".into()];
        s.no_proxy = true;
        fs::rename("lock", "wayland.lock").unwrap();
        s.own_files();
        fs::set_permissions("olo-app-server", fs::Permissions::from_mode(0o600)).unwrap();
        s.start_server();
        fs::set_permissions("olo-app-server", fs::Permissions::from_mode(0o700)).unwrap();

        for path in [s.wayland_path(), s.ipc_path.clone()] {
            fs::rename(&path, "original").unwrap();
            let other = UnixListener::bind(&path).unwrap();
            other.set_nonblocking(true).unwrap();
            assert!(s.check_server_at(Instant::now() + SERVER_RETRY).is_err());
            assert_eq!(s.server.pid, 0);
            let _client = UnixStream::connect(&path).unwrap();
            other.accept().expect("a new client must still reach the replacement");
            fs::rename("original", path).unwrap();
        }
        fs::rename("wayland.lock", "old-lock").unwrap();
        fs::write("wayland.lock", "new owner").unwrap();
        assert!(s.check_server_at(Instant::now() + SERVER_RETRY).is_err());
        assert_eq!(fs::read("wayland.lock").unwrap(), b"new owner");
        assert_eq!(s.server.pid, 0);
    });
}

#[test]
fn an_agent_screen_recovers_a_lost_ipc_name_while_the_old_server_still_answers() {
    private_session(Some("private"), |s| {
        s.backend = vec!["--headless".into(), "1280x800".into()];
        s.no_proxy = true;
        fs::rename("lock", "wayland.lock").unwrap();
        s.own_files();
        s.start_server();
        let old = s.server.pid;
        let held = UnixStream::connect(&s.ipc_path).unwrap();
        fs::remove_file(&s.ipc_path).unwrap();
        assert_eq!(answer(&held), old);

        s.server_timeout(Duration::from_secs(13));
        assert_ne!(s.server.pid, old);
        assert_eq!(s.server.restarts, 1);
        assert_eq!(answer(&UnixStream::connect(&s.ipc_path).unwrap()), s.server.pid);
        assert_eq!(answer(&connect(s)), s.server.pid);
    });
}

#[test]
fn an_agent_screen_can_list_itself_again_only_while_it_owns_the_launch() {
    lost_screen_record(Loss::Listing, |kept, _| fs::write(kept.join("archived"), b"").unwrap());
}

#[test]
fn a_screen_recovers_its_record_across_ipc_rebind_but_respects_changed_settings() {
    lost_screen_record(Loss::Rebind, |kept, _| {
        // Change the saved screen in place. Its file still has the same inode.
        fs::write(kept.join("screen.json"), br#"{"width":1600,"height":900,"scale":1.0,"sound":true}"#).unwrap();
    });
}

#[test]
fn a_screen_leaves_a_new_owners_missing_record_alone() {
    lost_screen_record(Loss::Listing, |_, rt| {
        // The new controller outlasts its replacement listing.
        let owner = rt.join("private.owner.json");
        let mut other: serde_json::Value = serde_json::from_slice(&fs::read(&owner).unwrap()).unwrap();
        other["block_id"] = json!("two");
        other["screen_started"] = json!(43);
        fs::write(owner, serde_json::to_vec(&other).unwrap()).unwrap();
    });
}

#[test]
fn a_screen_recovers_a_listing_lost_while_upgrading_and_leaves_a_replacement_alone() {
    lost_screen_record(Loss::Upgrade, |_, rt| {
        fs::rename(rt.join("logs/private.log"), rt.join("old.log")).unwrap();
        fs::write(rt.join("logs/private.log"), b"new launch").unwrap();
    });
}

#[test]
fn a_screen_recovers_a_missing_wayland_name_and_listing_but_leaves_a_replacement_alone() {
    with_recovered_screen(Loss::Wayland, |s, path, _, _| {
        // Lose only the display this time. The original listing stays.
        let listing = fs::read(path).unwrap();
        fs::remove_file(s.wayland_path()).unwrap();
        let until = Instant::now() + Duration::from_secs(12);
        while !s.wayland_path().exists() {
            s.check_server();
            assert!(Instant::now() < until, "the running screen lost its public display");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(answer(&connect(s)), s.server.pid);
        assert_eq!(fs::read(path).unwrap(), listing);

        fs::rename(s.wayland_path(), "old-wayland").unwrap();
        let other = UnixListener::bind(s.wayland_path()).unwrap();
        other.set_nonblocking(true).unwrap();
        fs::remove_file(path).unwrap();

        let until = Instant::now() + Duration::from_secs(12);
        while s.check_server_at(Instant::now()).is_ok() {
            assert!(Instant::now() < until, "the old screen kept running without its listing");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!path.exists());
        let _client = connect(s);
        other.accept().expect("a new client must reach the replacement");
    });
}

#[test]
fn a_replacement_ipc_reply_cannot_keep_an_unlisted_screen_running() {
    with_recovered_screen(Loss::Listing, |s, path, _, _| {
        let other = UnixListener::bind("other-ipc").unwrap();
        other.set_nonblocking(true).unwrap();
        fs::rename("other-ipc", &s.ipc_path).unwrap();
        fs::remove_file(path).unwrap();
        let until = Instant::now() + Duration::from_secs(8);
        let mut answered = false;
        loop {
            if let Ok((mut client, _)) = other.accept() {
                client.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                let mut ping = [0; b"{\"type\":\"ping\"}\n".len()];
                client.read_exact(&mut ping).unwrap();
                assert_eq!(&ping, b"{\"type\":\"ping\"}\n");
                client.write_all(b"{\"type\":\"pong\"}\n").unwrap();
                answered = true;
            }
            if s.check_server_at(Instant::now()).is_err() {
                break;
            }
            assert!(Instant::now() < until, "another listener kept the old screen running");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(answered && !path.exists());
        let _client = UnixStream::connect(&s.ipc_path).unwrap();
        other.accept().expect("the old screen displaced the new IPC listener");
    });
}

#[test]
fn an_exited_server_is_not_listed_on_its_last_reply() {
    exit_during_recovery(false);
}

#[test]
fn a_missing_display_does_not_restart_a_server_that_quit() {
    exit_during_recovery(true);
}

fn exit_during_recovery(lose_display: bool) {
    with_recovered_screen(Loss::Listing, |s, path, _, rt| {
        let lock = fs::File::open(rt.join("private.lifecycle.lock")).unwrap();
        lock.try_lock().unwrap();
        let mut client = connect(s);
        let server = answer(&client);
        fs::remove_file(path).unwrap();
        if lose_display {
            fs::remove_file(s.wayland_path()).unwrap();
        }
        let mark = Instant::now();
        while !s.watchdog.answered_after(mark + Duration::from_millis(150)) {
            assert!(mark.elapsed() < Duration::from_secs(12));
            s.check_server();
            std::thread::sleep(Duration::from_millis(20));
        }

        // Leave the clean exit for the next reap, as if it happened
        // between collecting the other children and checking the listing.
        client.write_all(b"x").unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            // SAFETY: observe this fixture's server without collecting it.
            unsafe {
                let mut info = std::mem::zeroed();
                assert_eq!(libc::waitid(libc::P_PID, server as _, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT), 0);
                if info.si_pid() == server {
                    break;
                }
            }
            assert!(Instant::now() < until, "server did not quit");
            std::thread::sleep(Duration::from_millis(10));
        }
        lock.unlock().unwrap();
        s.check_server();
        assert!(!path.exists(), "published a dead screen");
        assert_eq!(s.server.pid, server);
        assert_eq!(s.wayland_path().exists(), !lose_display);
    });
}

#[test]
fn an_agent_screen_proxy_upgrade_keeps_queued_and_connected_clients() {
    private_session(Some("private"), |s| {
        s.backend = vec!["--headless".into(), "1280x800".into()];
        fs::rename("lock", "wayland.lock").unwrap();
        s.own_files();
        program("olo-wlproxy");
        s.start_server();
        let mut existing = connect(s);
        let old = answer(&existing);
        existing.write_all(b"q").unwrap();
        let mut ready = [0];
        existing.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"q");

        let queued = connect(s);
        fs::rename("olo-wlproxy", "previous").unwrap();
        program("olo-wlproxy");
        s.renew_proxy_if_upgraded();
        assert_ne!(answer(&queued), old, "the new proxy left a client queued on the old listener");
        existing.write_all(b".").unwrap();
        assert_eq!(answer(&existing), old);
    });
}

#[test]
fn upgrading_the_proxy_leaves_another_screens_public_listener_alone() {
    private_session(Some("private"), |s| {
        s.backend = vec!["--headless".into(), "1280x800".into()];
        fs::rename("lock", "wayland.lock").unwrap();
        s.own_files();
        program("olo-wlproxy");
        s.start_server();
        let existing = connect(s);
        let old = answer(&existing);
        let other = UnixListener::bind("other").unwrap();
        fs::rename("other", s.wayland_path()).unwrap();
        fs::rename("olo-wlproxy", "previous").unwrap();
        program("olo-wlproxy");
        s.renew_proxy_if_upgraded();
        assert_eq!(answer(&existing), old);
        other.set_nonblocking(true).unwrap();
        let _client = connect(s);
        other.accept().expect("the upgrade displaced another screen's listener");
    });
}

enum Loss {
    Listing,
    Rebind,
    Upgrade,
    Wayland,
}

fn lost_screen_record(loss: Loss, invalidate: impl FnOnce(&Path, &Path)) {
    with_recovered_screen(loss, |s, path, kept, rt| {
        let server = s.server.pid;
        invalidate(kept, rt);
        fs::remove_file(path).unwrap();
        let mark = Instant::now();
        let until = mark + Duration::from_secs(20);
        while !s.watchdog.answered_after(mark + Duration::from_millis(150)) {
            assert!(Instant::now() < until, "the test server stopped answering");
            s.check_server();
            std::thread::sleep(Duration::from_millis(20));
        }
        s.check_server();
        assert!(!path.exists(), "the supervisor listed the screen again after its ownership changed");
        assert_eq!(answer(&connect(s)), server, "ambiguous ownership stopped the server");
    });
}

fn with_recovered_screen(loss: Loss, check: impl FnOnce(&mut Session, &Path, &Path, &Path)) {
    private_session(Some("private"), |s| {
        let rt = olo_xdg::screens_runtime_dir(&runtime_dir());
        let kept = olo_xdg::screens_state_dir().join("private");
        fs::create_dir_all(rt.join("logs")).unwrap();
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("screen.json"), br#"{"width":1280,"height":800,"scale":1.0,"sound":false}"#).unwrap();
        let lock = fs::File::create(rt.join("private.lifecycle.lock")).unwrap();
        let log = fs::File::create(rt.join("logs/private.log")).unwrap();
        // Reproduce the launcher's own standard output in this isolated test child.
        let original = std::io::stdout().as_fd().try_clone_to_owned().unwrap();
        // SAFETY: valid descriptors, confined to this test's private process.
        assert_eq!(unsafe { libc::dup2(log.as_raw_fd(), 1) }, 1);
        s.backend = vec!["--headless".into(), "1280x800".into()];
        s.no_proxy = true;
        fs::rename("lock", "wayland.lock").unwrap();
        let path = rt.join("private.json");
        let pid = std::process::id();
        let record = serde_json::to_vec(&json!({
            "name": "private", "pid": pid, "start_ticks": upgrade::start_time(pid as i32).unwrap(),
            "wayland_display": s.display, "olo_socket": s.ipc_path, "launch_token": vec![7; 16],
            "width": 1280, "height": 800, "scale": 1., "sound": false, "started": 42, "extra": "kept"
        }))
        .unwrap();
        let draft = rt.join(".olo-screen-test");
        fs::write(&draft, []).unwrap();
        let owner = serde_json::to_vec(&json!({
            "session_id": "test", "block_id": "one", "screen_pid": pid,
            "screen_start_ticks": upgrade::start_time(pid as i32).unwrap(), "screen_started": 42
        }))
        .unwrap();
        fs::write(rt.join("private.owner.json"), &owner).unwrap();
        fs::set_permissions(&rt, fs::Permissions::from_mode(0o700)).unwrap();
        for p in [draft.clone(), rt.join("private.lifecycle.lock"), rt.join("logs/private.log"), rt.join("private.owner.json"), kept.join("screen.json")] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o600)).unwrap();
        }
        lock.try_lock().unwrap();
        s.own_files();
        s.record = screen_record::Record::launch(s, draft.file_name().unwrap());
        s.start_server();
        s.watchdog = watchdog::Watchdog::start(s.ipc_path.clone());
        fs::write(&draft, &record).unwrap();
        fs::rename(&draft, &path).unwrap();
        let options = kept.join("screen.json");
        let new = kept.join("options");
        fs::copy(&options, &new).unwrap();
        fs::rename(new, options).unwrap();
        let original_server = s.server.pid;
        s.check_server();

        // Lose the record before the supervisor has seen its first reply.
        fs::remove_file(&path).unwrap();
        if matches!(loss, Loss::Wayland) {
            fs::remove_file(s.wayland_path()).unwrap();
        }
        let resume_listing = |s: &mut Session| {
            // At exec the new supervisor has only what the old one handed over.
            let handoff = s.record.as_ref().and_then(|record| record.handoff(s)).map(|(proof, file)| (proof, file.try_clone().unwrap()));
            s.record = None;
            s.record = handoff.and_then(|(proof, file)| screen_record::Record::resume(s, proof, Some(file)));
        };
        if matches!(loss, Loss::Upgrade | Loss::Wayland) {
            resume_listing(s);
        }
        let until = Instant::now() + Duration::from_secs(20);
        let removed = Instant::now();
        while !s.watchdog.answered_after(removed + Duration::from_millis(150)) {
            s.check_server();
            assert!(Instant::now() < until, "the test server never answered");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!path.exists(), "another operation held the lifecycle lock");
        lock.unlock().unwrap();
        if matches!(loss, Loss::Rebind) {
            // The last ping succeeded, but its IPC name vanishes before
            // the supervisor gets its first chance to restore the listing.
            fs::remove_file(&s.ipc_path).unwrap();
            s.check_server();
            assert!(!path.exists(), "restored a screen with no IPC listener");
            // The installed supervisor changes before the watchdog
            // can rebind its missing IPC name.
            resume_listing(s);
            s.server_timeout(Duration::from_secs(13));
            assert_ne!(s.server.pid, original_server);
            s.check_server();
            assert!(!path.exists(), "restored the listing on the old server's reply");
        }
        if matches!(loss, Loss::Wayland) {
            while !s.wayland_path().exists() {
                s.check_server();
                assert!(!path.exists(), "published before a fresh reply");
                assert!(Instant::now() < until, "the display stayed unreachable while IPC answered");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let server = s.server.pid;
        while !path.exists() {
            s.check_server();
            assert!(Instant::now() < until, "the running screen stayed unlisted");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fs::read(&path).unwrap(), record);
        assert_eq!(fs::read(rt.join("private.owner.json")).unwrap(), owner);
        assert_eq!(answer(&connect(s)), server);
        check(s, &path, &kept, &rt);
        // SAFETY: restore the parent's pipe before the test runner reports its result.
        assert_eq!(unsafe { libc::dup2(original.as_raw_fd(), 1) }, 1);
    });
}

#[test]
fn missing_proxy_at_start_gives_the_server_the_public_socket_even_after_reload() {
    private(|s| {
        let pending = connect(s);
        s.start_server();
        assert_eq!(answer(&pending), s.server.pid);
        s.reload();
        assert_eq!(answer(&connect(s)), s.server.pid);
    });
}

#[test]
fn missing_proxy_after_a_crash_falls_back_only_if_the_restart_fails() {
    private(|s| {
        program("olo-wlproxy");
        s.start_server();
        let server = s.server.pid;
        stop_proxy(s);
        assert_eq!(s.server.pid, server);
        assert_ne!(answer(&connect(s)), server);
        fs::remove_file("olo-wlproxy").unwrap();
        stop_proxy(s);
        assert_eq!(answer(&connect(s)), s.server.pid);
    });
}

#[test]
fn repairing_ipc_leaves_a_replacement_direct_listener_alone_when_the_proxy_stops() {
    private(|s| {
        fs::rename("lock", "wayland.lock").unwrap();
        s.own_files();
        program("olo-wlproxy");
        s.start_server();

        assert_eq!(answer(&UnixStream::connect(s.direct_path()).unwrap()), s.server.pid);
        let other = UnixListener::bind("other").unwrap();
        fs::rename("other", s.direct_path()).unwrap();
        fs::remove_file(&s.ipc_path).unwrap();
        s.reload();
        assert_eq!(answer(&UnixStream::connect(&s.ipc_path).unwrap()), s.server.pid);

        fs::remove_file("olo-wlproxy").unwrap();
        stop_proxy(s);
        assert_eq!(answer(&connect(s)), s.server.pid);
        other.set_nonblocking(true).unwrap();
        let _client = UnixStream::connect(s.direct_path()).expect("proxy cleanup removed another listener");
        other.accept().expect("the replacement no longer receives its clients");
    });
}

#[test]
fn missing_proxy_interpreter_cannot_retire_the_working_listener_on_upgrade() {
    private(|s| {
        program("olo-wlproxy");
        s.start_server();
        let existing = connect(s);
        let old = answer(&existing);
        let socket = identity(&s.wayland_path());
        fs::rename("olo-wlproxy", "saved").unwrap();
        fs::write("olo-wlproxy", "#!/missing/interpreter\n").unwrap();
        fs::set_permissions("olo-wlproxy", fs::Permissions::from_mode(0o700)).unwrap();
        s.renew_proxy_if_upgraded();
        assert_eq!(identity(&s.wayland_path()), socket, "a failed upgrade replaced the working socket");
        assert_eq!(answer(&connect(s)), old);
        fs::copy("saved", "olo-wlproxy").unwrap();
        s.renew_proxy_if_upgraded();
        assert_ne!(answer(&connect(s)), old);
        assert_eq!(answer(&existing), old);
        // If the replacement then fails, the old proxy still needs
        // to reach app_server while new clients use the public socket.
        fs::remove_file("olo-wlproxy").unwrap();
        stop_proxy(s);
        assert_eq!(answer(&existing), old);
        assert_eq!(answer(&connect(s)), s.server.pid);
        assert_eq!(answer(&UnixStream::connect(s.proxied_path()).unwrap()), s.server.pid);
        assert!(UnixStream::connect(s.direct_path()).is_err());
        // Another upgrade brings the proxy back. The public socket
        // already has a server and a connected client this time.
        let current = connect(s);
        let server = answer(&current);
        program("olo-wlproxy");
        let record = json!({"binary":null,"retired":s.retired,"server_listens":true});
        let pending = resume_with_idle_proxy(s, record);
        assert_eq!(answer(&current), server, "an upgrade disconnected a public client");
        assert_eq!(answer(&pending), server);
        assert_eq!(answer(&existing), old);
    });
}

/// Simulate the handoff after a proxy stopped. The old listener still
/// accepts connections into its queue while the session re-executes.
fn resume_with_idle_proxy(s: &mut Session, mut record: serde_json::Value) -> UnixStream {
    use std::os::fd::IntoRawFd;
    let (direct, proxied, child) = s.proxy.take().unwrap();
    assert!(end_children(&[child.pid], Duration::from_secs(2), KILLED_WAIT).is_empty());
    let pending = connect(s);
    record["direct_fd"] = json!(direct.into_raw_fd());
    record["proxied_fd"] = json!(proxied.into_raw_fd());
    record["child"] = json!({"argv":["olo-wlproxy"],"pid":0});
    let files = record.get_mut("files").map(serde_json::Value::take);
    let mut state = json!({
        "display": s.display, "backend": ["--headless"],
        "wayland_fd": s.wayland.try_clone().unwrap().into_raw_fd(),
        "ipc_fd": s.ipc.try_clone().unwrap().into_raw_fd(),
        "lock_fd": s.lock.try_clone().unwrap().into_raw_fd(),
        "server": {"argv":["olo-app-server"],"pid": s.server.pid}, "shell": [],
        "reloading": false, "nudge": false, "proxy": record
    });
    if let Some(files) = files {
        state["files"] = files;
    }
    *s = Session::resume(serde_json::from_value(state).unwrap(), Ok(None));
    pending
}

#[test]
fn missing_proxy_restored_by_a_skipped_upgrade_keeps_native_clients_connected() {
    private(|s| {
        program("olo-wlproxy");
        s.start_server();
        let native = UnixStream::connect(s.direct_path()).unwrap();
        let server = answer(&native);
        // Before proxy upgrades, only the sockets and child were saved.
        let pending = resume_with_idle_proxy(s, json!({}));
        assert_eq!(answer(&native), server, "an upgrade disconnected a running app");
        assert_ne!(answer(&pending), server);
    });
}

#[test]
fn a_resumed_session_leaves_a_replacement_direct_listener_alone() {
    replacement_direct_listener(true);
}

#[test]
fn a_legacy_resume_leaves_a_replacement_direct_listener_alone() {
    replacement_direct_listener(false);
}

fn replacement_direct_listener(with_files: bool) {
    private(|s| {
        program("olo-wlproxy");
        s.start_server();
        let held = identity(&s.direct_path()).unwrap();
        let other = UnixListener::bind("other").unwrap();
        fs::rename("other", s.direct_path()).unwrap();
        fs::remove_file("olo-wlproxy").unwrap();
        let state = if with_files { json!({"files":{"direct":held}}) } else { json!({}) };
        let pending = resume_with_idle_proxy(s, state);
        assert_eq!(answer(&pending), s.server.pid);
        other.set_nonblocking(true).unwrap();
        let mut client = UnixStream::connect(s.direct_path()).expect("resume removed another listener");
        client.write_all(b"!").unwrap();
        // An older upgrade can leave one empty ownership check queued.
        let mut marker = [0];
        for _ in 0..=usize::from(!with_files) {
            let (mut connection, _) = other.accept().expect("the replacement no longer receives clients");
            connection.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            if connection.read(&mut marker).unwrap() != 0 {
                break;
            }
        }
        assert_eq!(&marker, b"!");
    });
}

#[test]
fn missing_proxy_inherited_on_upgrade_still_serves_queued_clients() {
    private(|s| {
        program("olo-wlproxy");
        s.start_server();
        fs::remove_file("olo-wlproxy").unwrap();
        let pending = resume_with_idle_proxy(s, json!({"binary":null,"retired":[]}));
        assert_eq!(answer(&pending), s.server.pid);
        assert!(!s.direct_path().exists(), "left the old private listener behind");
    });
}
