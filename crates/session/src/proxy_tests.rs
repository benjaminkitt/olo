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
        if request == b'x':
            raise SystemExit(0)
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
        [CASE, "PATH", "HOME", "TMPDIR", "XDG_RUNTIME_DIR"].into_iter().map(|v| (v.into(), root.into())).chain(screen.map(|name| ("OLO_SCREEN".into(), name.into()))).collect()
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
    let state = json!({
        "display": s.display, "backend": ["--headless"],
        "wayland_fd": s.wayland.try_clone().unwrap().into_raw_fd(),
        "ipc_fd": s.ipc.try_clone().unwrap().into_raw_fd(),
        "lock_fd": s.lock.try_clone().unwrap().into_raw_fd(),
        "server": {"argv":["olo-app-server"],"pid": s.server.pid}, "shell": [],
        "reloading": false, "nudge": false, "proxy": record
    });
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
fn missing_proxy_inherited_on_upgrade_still_serves_queued_clients() {
    private(|s| {
        program("olo-wlproxy");
        s.start_server();
        fs::remove_file("olo-wlproxy").unwrap();
        let pending = resume_with_idle_proxy(s, json!({"binary":null,"retired":[]}));
        assert_eq!(answer(&pending), s.server.pid);
    });
}
