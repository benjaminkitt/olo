//! The bridges an app starts over SSH: each is told its person in its first line of input,
//! never on its command line, and serves nothing without it; the QUIC bridge ends with that
//! SSH channel, and the largest reply a person's app is sent crosses it whole; a person's
//! presence channel is the SSH account's person whatever the app says.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "../../../tools/dev/test_socket.rs"]
mod socket;
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../src/test_dir.rs"]
mod test_dir;

/// The hello an app writes first to a bridge it starts (`olo_armada_proto::bridge`).
fn hello(handle: &str, email: &str, name: &str, key_fp: Option<&str>) -> String {
    olo_armada_proto::bridge::BridgeHello { handle: handle.into(), email: email.into(), name: name.into(), key_fp: key_fp.map(str::to_owned), writer: None }.line()
}

/// `olo-armadad bridge rpc` is told its person in its first line of input, as the flags of
/// `stdio-bridge` told it and nothing more: a request is passed on as theirs, known by the
/// key's fingerprint it says (as `--key-fp`), whatever the hello claims of how they are
/// known and whoever the request says it is from; a second hello is a request it reads as
/// none, never a new person. Without a hello it serves nothing and ends, exit 2, in words:
/// its input ended, a first line that isn't one, one longer than a hello's 4 KiB, or none
/// within 10 s (each would otherwise have served no one, or held a process on the host
/// for good).
#[test]
fn a_bridge_is_told_its_person_in_its_first_line_and_serves_nothing_without_it() {
    use std::os::unix::net::UnixListener;
    let dir = test_dir::TestDir::new("hello");
    let sock = dir.join("d.sock");
    let daemon = UnixListener::bind(&sock).unwrap();
    let bridge = |input: Option<&[u8]>| {
        let mut started = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .args(["bridge", "rpc", "--sock"])
            .arg(&sock)
            .env("HOME", &*dir)
            .env_remove("OLO_ARMADA_KEY_FP")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(bytes) = input {
            let mut app = started.stdin.take().unwrap();
            app.write_all(bytes).unwrap();
        }
        started
    };
    // (Those refused first, all at once: the one given nothing, its input held open,
    // takes the 10 s.)
    let mut silent = bridge(None);
    let held_open = silent.stdin.take();
    let refused = [
        ("its input ended", "its input ended", bridge(Some(b""))),
        ("a first line that isn't a hello", "isn’t", bridge(Some(b"{\"id\":1}\n"))),
        ("a first line past 4 KiB", "longer than", bridge(Some(format!("OLO-ARMADA-BRIDGE {{\"handle\":\"{}\"}}\n", "s".repeat(4096)).as_bytes()))),
        ("no line within 10 s", "within 10 s", silent),
    ];
    for (what, words, child) in refused {
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{what}: {said}");
        assert!(said.contains(words) && said.contains("nothing served") && out.stdout.is_empty(), "{what}: {said}");
    }
    drop(held_open);
    daemon.set_nonblocking(true).unwrap();
    assert!(daemon.accept().is_err(), "a bridge with no hello reached the daemon");
    daemon.set_nonblocking(false).unwrap();

    use olo_armada_proto::{AuthLevel, CallerContext, Request, RpcEnvelope, UserIdentity};
    let ana = UserIdentity { handle: "ana".into(), email: "ana@example.com".into(), display_name: "Ana".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
    let envelope = |id: u64| RpcEnvelope { id, caller: CallerContext { user: Some(ana.clone()), ..Default::default() }, request: Request::TreeList }.line().unwrap();
    let claims = r#"OLO-ARMADA-BRIDGE {"handle":"sam","email":"sam@example.com","name":"Sam","key_fp":"SHA256:samfp","auth_level":{"kind":"local_peer","uid":0},"verified":true}"#;
    let second = hello("eve", "eve@example.com", "Eve", None);
    let mut child = bridge(Some(format!("{claims}\n{}\n{second}{}\n", envelope(1), envelope(2)).as_bytes()));
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut answered = Vec::new();
    // (The bridge opens a single persistent BRIDGE_RPC connection carrying the hello's person,
    // then sends both requests over it without reconnecting; the second hello between them is
    // rejected as invalid_json.)
    daemon.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let held = loop {
        match daemon.accept() {
            Ok((held, _)) => break held,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("BRIDGE_RPC handshake never reached the daemon (10 s): {e}"),
        }
    };
    held.set_nonblocking(false).unwrap();
    held.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut from_bridge = BufReader::new(held.try_clone().unwrap());
    let mut handshake = String::new();
    from_bridge.read_line(&mut handshake).unwrap();
    let ident_json = handshake.trim().strip_prefix("BRIDGE_RPC ").unwrap_or_else(|| panic!("expected BRIDGE_RPC handshake: {handshake}"));
    let bridge_user: UserIdentity = serde_json::from_str(ident_json).unwrap_or_else(|e| panic!("invalid BRIDGE_RPC identity ({e}): {ident_json}"));
    assert_eq!(
        (bridge_user.handle.as_str(), bridge_user.display_name.as_str(), &bridge_user.auth_level),
        ("sam", "Sam", &AuthLevel::VerifiedKey { fingerprint: "SHA256:samfp".into() }),
        "BRIDGE_RPC identity isn't the hello's person: {bridge_user:?}"
    );
    writeln!(&held, "OK").unwrap();
    for id in [1, 2] {
        let mut asked = String::new();
        from_bridge.read_line(&mut asked).unwrap();
        let asked: RpcEnvelope = serde_json::from_str(&asked).unwrap_or_else(|e| panic!("request {id} passed on isn't an envelope ({e}): {asked}"));
        assert_eq!(asked.id, id);
        writeln!(&held, "{}", serde_json::json!({ "id": id, "ok": true })).unwrap();
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        answered.push(line);
        if id == 1 {
            // (The second hello, between them: read as a request, and none.)
            let mut refused = String::new();
            out.read_line(&mut refused).unwrap();
            assert!(refused.contains("invalid_json"), "a second hello was taken for something: {refused}");
        }
    }
    assert!(daemon.accept().is_err(), "BRIDGE_RPC opened a second Unix connection unexpectedly");
    assert!(answered.iter().all(|a| a.contains("\"ok\":true")), "{answered:?}");
    drop(child.stdin.take());
    let _ = child.kill();
    let _ = child.wait();
}

/// Once its SSH channel closes (the app gone, or the app giving up on QUIC), the bridge
/// ends at once and frees its port. It served on for a minute, till QUIC gave up, holding
/// a port the host had fixed: an app reconnecting meanwhile found it "already in use" and
/// fell back to SSH.
#[test]
fn the_quic_bridge_ends_when_its_ssh_channel_closes() {
    let dir = test_dir::TestDir::new("quic-bridge");
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .args(["bridge", "quic"])
        .env("HOME", &*dir)
        .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    bridge.stdin.as_mut().unwrap().write_all(hello("sam", "sam@example.com", "Sam", None).as_bytes()).unwrap();
    let mut ready = String::new();
    BufReader::new(bridge.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    assert!(ready.contains("\"ready\":true"), "the bridge didn't say it was ready: {ready}");

    drop(bridge.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    let ended = loop {
        if let Some(status) = bridge.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if ended.is_none() {
        let _ = bridge.kill();
        let _ = bridge.wait();
    }
    assert!(ended.is_some(), "the bridge still served 5 s after its SSH channel closed");
}

/// The most a terminal's copy can be (`PTY_COPY_MOST`, 8 MiB: 11,184,812 bytes of base64
/// in its reply) reaches a person's app whole, and in time, by both roads to a daemon: its
/// unix socket, and QUIC through this bridge as an app on another computer has it. No
/// reader on either road may bound a reply line below that, or stall it. (ARMADA-HOST-1 B:
/// the bound was chosen as what one reply carries; each road's time is printed.)
#[test]
#[ignore = "live: a daemon with a terminal, and the QUIC bridge to it"]
fn the_largest_copy_a_terminal_keeps_reaches_an_app_over_the_socket_and_quic() {
    let dir = test_dir::TestDir::new("copy");
    std::fs::create_dir_all(dir.join("home")).unwrap();
    // (A runtime folder of its own: a daemon of this account takes its agents' sockets'
    // folder from it, and removes the run folders there that aren't its own.)
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(dir.join("run")).unwrap();
    let sock = dir.join("state/armadad.sock");
    let ours = |c: &mut Command| {
        c.env("HOME", dir.join("home")).env("OLO_ARMADA_STATE_DIR", dir.join("state")).env("OLO_ARMADA_SOCK", &sock).env("XDG_RUNTIME_DIR", dir.join("run"));
        for k in ["OLO_ARMADA_AGENT", "OLO_ARMADA_TREE", "OLO_ARMADA_SESSION", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
            c.env_remove(k);
        }
    };
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_olo-armadad"));
    ours(daemon.arg("daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()));
    let daemon = daemon.process_group(0).spawn().unwrap();
    let mut bridge: Option<std::process::Child> = None;
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let began = Instant::now();
        while !sock.exists() {
            assert!(began.elapsed() < Duration::from_secs(10), "the daemon didn't start");
            std::thread::sleep(Duration::from_millis(50));
        }
        // (Its offer says the copy's terminal and number, as an app hears it.)
        let mut pushes = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        pushes.write_all(b"SUBSCRIBE_PUSH\n").unwrap();
        pushes.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut pushes = BufReader::new(pushes);
        // A program that copies 8 MiB of "x" by kitty's clipboard protocol (OSC 52's whole
        // escape is bounded below that by libghostty), 128 KiB to a piece with a pause
        // between: its 11 MB of escapes all at once are pushed to every reader as its
        // output faster than the daemon writes them, and a reader 128 pushes behind is
        // dropped, this one before the offer came (ARMADA-HOST-1 B, told the lead).
        let program = r#"printf '\033]5522;type=write\033\\'; i=0; while [ $i -lt 64 ]; do printf '\033]5522;type=wdata:mime=dGV4dC9wbGFpbg==;'; head -c 131072 /dev/zero | tr '\0' x | base64 -w0; printf '\033\\'; sleep 0.05; i=$((i + 1)); done; printf '\033]5522;type=wdata\033\\'; exec sleep 600"#;
        // (Its project first: every agent is in one, ARMADA-HOST-12.)
        let mut made = Command::new(env!("CARGO_BIN_EXE_oa"));
        ours(made.args(["project", "create", "site", "--folder"]).arg(&*dir));
        let made = made.output().unwrap();
        assert!(made.status.success(), "oa project create: {}", String::from_utf8_lossy(&made.stderr));
        let mut add = Command::new(env!("CARGO_BIN_EXE_oa"));
        ours(add.args(["agent", "add", "site", "copier", "--cli", "command", "--cwd"]).arg(&*dir).args(["--start", "--", "/bin/sh", "-c", program]));
        let added = add.output().unwrap();
        assert!(added.status.success(), "oa agent add: {}", String::from_utf8_lossy(&added.stderr));
        // (The program's 11 MB of escapes come first, as its output pushed to every reader: a
        // reader that parses each falls 128 pushes behind and is dropped. Only the offer is
        // read.)
        let offer = loop {
            let mut line = String::new();
            assert!(pushes.read_line(&mut line).unwrap_or(0) > 0, "the push stream ended before the program's copy was offered (a reader 128 pushes behind is dropped)");
            if !line.starts_with(r#"{"push":"pty_copied""#) {
                continue;
            }
            let push: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
            if push["push"] == "pty_copied" && push["data"]["handle"] == "copier" {
                break push["data"].clone();
            }
        };
        drop(pushes);
        assert_eq!(offer["bytes"], 8 << 20, "the offer's size: {offer}");

        let rpc = |method: &str, params: serde_json::Value| -> serde_json::Value {
            let caller = serde_json::json!({ "user": { "handle": "zoe", "email": "zoe@example.com", "display_name": "Zoe", "auth_level": { "kind": "local_peer", "uid": 1000 } } });
            let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            writeln!(s, "{}", serde_json::json!({ "id": 1, "caller": caller, "request": { "method": method, "params": params } })).unwrap();
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        };
        let take = serde_json::json!({ "tree_id": "site", "handle": "copier", "pty_id": offer["pty_id"], "id": offer["id"] });
        let whole = |reply: &serde_json::Value| {
            let text = reply["data"]["data"]["text"].as_str().unwrap_or_default();
            // (8 MiB of "x": "eHh4" again and again, its last two bytes "eHg=".)
            text.len() == 11_184_812 && text.as_bytes()[..text.len() - 4].chunks(4).all(|c| c == b"eHh4") && text.ends_with("eHg=")
        };
        let at = Instant::now();
        let by_socket = rpc("pty_copy_take", take.clone());
        let socket_took = at.elapsed();
        assert!(by_socket["ok"] == true && whole(&by_socket), "the copy didn't come whole by the socket: {}", by_socket["error"]);

        let mut started = Command::new(env!("CARGO_BIN_EXE_olo-armadad"));
        ours(started.args(["bridge", "quic"]).env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()));
        let child = bridge.insert(started.spawn().unwrap());
        child.stdin.as_mut().unwrap().write_all(hello("kim", "kim@example.com", "Kim", None).as_bytes()).unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        let ready: serde_json::Value = serde_json::from_str(&ready).expect("the bridge's handshake");
        let (port, pin, token) = (ready["port"].as_u64().unwrap() as u16, ready["cert_sha384"].as_str().unwrap().to_owned(), ready["token"].as_str().unwrap().to_owned());
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let (by_quic, quic_took) = rt.block_on(async {
            use tokio::io::AsyncBufReadExt as _;
            let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Pinned(pin)))
                .with_no_client_auth();
            tls.alpn_protocols = vec![olo_armada_proto::QUIC_ALPN.to_vec()];
            let crypto = olo_pqc::quic::client(tls).unwrap();
            let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
            let conn = endpoint.connect(([127, 0, 0, 1], port).into(), "olo-armadad").unwrap().await.expect("the QUIC handshake");
            let at = Instant::now();
            let (mut send, recv) = conn.open_bi().await.unwrap();
            let envelope = serde_json::json!({ "id": 2, "caller": {}, "request": { "method": "pty_copy_take", "params": take } });
            send.write_all(format!("AUTH {token} RPC\n{envelope}\n").as_bytes()).await.unwrap();
            let _ = send.finish();
            let mut line = String::new();
            tokio::io::BufReader::new(recv).read_line(&mut line).await.unwrap();
            let took = at.elapsed();
            (serde_json::from_str::<serde_json::Value>(&line).unwrap(), took)
        });
        assert!(by_quic["ok"] == true && whole(&by_quic), "the copy didn't come whole by QUIC: {}", by_quic["error"]);
        eprintln!("an 8 MiB copy's reply (11,184,812 bytes of base64): {socket_took:?} by the unix socket, {quic_took:?} by QUIC on loopback");
        assert!(socket_took < Duration::from_secs(5) && quic_took < Duration::from_secs(10), "the largest reply took {socket_took:?} by the socket, {quic_took:?} by QUIC");
        let _ = rpc("agent_stop", serde_json::json!({ "tree_id": "site", "handle": "copier" }));
    }));
    if let Some(mut child) = bridge {
        drop(child.stdin.take());
        let _ = child.kill();
        let _ = child.wait();
    }
    stop_daemon(daemon);
    if let Err(e) = outcome {
        std::panic::resume_unwind(e);
    }
}

/// A PTY starts a new session. Stop its program even if the test failed
/// before agent_stop, then stop the daemon's private process group.
fn stop_daemon(mut daemon: std::process::Child) {
    use olo_armada_pty::tree::{Below, below};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    let root = daemon.id() as i32;
    let (mut found, mut todo) = (Vec::new(), vec![root]);
    let mut seen = std::collections::HashSet::from([root]);
    while let Some(p) = todo.pop() {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{p}/task")) else { continue };
        for task in tasks.flatten() {
            for kid in std::fs::read_to_string(task.path().join("children")).unwrap_or_default().split_whitespace().filter_map(|k| k.parse::<i32>().ok()) {
                if !seen.insert(kid) {
                    continue;
                }
                // SAFETY: pidfd_open returns a new descriptor or -1. Check
                // ancestry after opening it in case the PID has been reused.
                let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, kid, 0) } as i32;
                if raw < 0 {
                    continue;
                }
                let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                if !matches!(below(kid, root), Below::At(_)) {
                    continue;
                }
                found.push(fd);
                todo.push(kid);
            }
        }
    }
    for fd in found.into_iter().rev() {
        // SAFETY: each descriptor still identifies the child checked above.
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), libc::SIGKILL, std::ptr::null::<libc::siginfo_t>(), 0) };
    }
    // SAFETY: both tests give this child a private group. It has not been reaped.
    unsafe { libc::kill(-root, libc::SIGKILL) };
    test_child::wait(&mut daemon, Instant::now() + HUNG);
}

/// The bridge's own certificate, known by the digest its handshake line gave (as the app
/// pins it).
#[derive(Debug)]
struct Pinned(String);

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match olo_pqc::tls::sha384_hex(end_entity.as_ref()) == self.0 {
            true => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            false => Err(rustls::Error::General("not the bridge's certificate".into())),
        }
    }

    fn verify_tls12_signature(&self, _m: &[u8], _c: &rustls::pki_types::CertificateDer<'_>, _d: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("no TLS 1.2".into()))
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &rustls::pki_types::CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &olo_pqc::tls::strict_provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        olo_pqc::tls::strict_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// A person's app's presence channel over SSH (`bridge present`) makes
/// present the person the bridge was started as, by SSH, whatever the app's header says
/// of who it is and how it came; of that header only the channel it replaces passes. Then
/// the daemon's pushes reach the app, and where the app says it is reaches the daemon.
#[test]
fn a_presence_channel_over_ssh_is_the_bridges_person() {
    use olo_armada_proto::presence::{PresenceVia, Presenting};
    let dir = test_dir::TestDir::new("present");
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .args(["bridge", "present"])
        .arg("--sock")
        .arg(&sock)
        .env("HOME", &*dir)
        .env_remove("OLO_ARMADA_KEY_FP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut app = bridge.stdin.take().unwrap();
    app.write_all(hello("sam", "sam@example.com", "Sam", None).as_bytes()).unwrap();
    let zoe = olo_armada_proto::UserIdentity { handle: "zoe".into(), email: "zoe@example.com".into(), display_name: "Zoe".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
    let claimed = Presenting { quick: 1, ports: Default::default(), wire: olo_armada_proto::WIRE_LEVEL, user: Some(zoe), via: Some(PresenceVia::Local), replaces: Some(9), draws: Vec::new(), scoped_pty: true };
    writeln!(app, "{}", serde_json::to_string(&claimed).unwrap()).unwrap();
    let (mut held, _) = daemon.accept().unwrap();
    held.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut from_bridge = BufReader::new(held.try_clone().unwrap());
    let mut first = String::new();
    from_bridge.read_line(&mut first).unwrap();
    let said: Presenting = serde_json::from_str(first.strip_prefix("PRESENT ").expect("a presence header")).unwrap();
    assert_eq!(said.quick, 1);
    let user = said.user.expect("who is present");
    assert_eq!((user.handle.as_str(), user.display_name.as_str(), said.via, said.replaces, said.scoped_pty), ("sam", "Sam", Some(PresenceVia::Ssh), Some(9), true), "{first}");

    writeln!(held, "{{\"push\":\"present\",\"data\":{{\"conn\":4}}}}").unwrap();
    let mut out = BufReader::new(bridge.stdout.take().unwrap());
    let mut pushed = String::new();
    out.read_line(&mut pushed).unwrap();
    assert!(pushed.contains("\"conn\":4"), "the daemon's push didn't reach the app: {pushed}");
    writeln!(app, "{{\"says\":\"place\",\"place\":{{\"tree_id\":\"site\"}}}}").unwrap();
    let mut place = String::new();
    from_bridge.read_line(&mut place).unwrap();
    assert!(place.contains("\"site\""), "where the app is didn't reach the daemon: {place}");

    drop(app);
    let _ = bridge.kill();
    let _ = bridge.wait();
}

#[test]
fn a_forwarded_port_accepts_the_last_request_after_the_reply_ends() {
    use olo_armada_proto::ports::{Open, READY, VERSION};
    use std::io::Read as _;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = test_dir::TestDir::new("port-eof");
    let sock = dir.join("d.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let (mut output, writer) = UnixStream::pair().unwrap();
    output.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .args(["bridge", "port", "--sock"])
        .arg(&sock)
        .env("HOME", &*dir)
        .env_remove("OLO_ARMADA_KEY_FP")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut app = bridge.stdin.take().unwrap();
    app.write_all(hello("sam", "sam@example.com", "Sam", None).as_bytes()).unwrap();
    let user = olo_armada_proto::UserIdentity { handle: "sam".into(), email: "sam@example.com".into(), display_name: "Sam".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
    let open = Open { version: VERSION, user, ticket: "t".into(), id: "web".into(), revision: 1 };
    writeln!(app, "{}", serde_json::to_string(&open).unwrap()).unwrap();
    let mut host = socket::accept(&listener, "a port connection");
    let mut requests = BufReader::new(host.try_clone().unwrap());
    requests.read_line(&mut String::new()).unwrap();
    host.write_all(READY).unwrap();
    host.shutdown(std::net::Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    let ended = output.read_to_end(&mut reply);
    let sent = app.write_all(b"last request");
    drop(app);
    let status = test_child::wait(&mut bridge, Instant::now() + Duration::from_secs(5));
    let mut body = Vec::new();
    requests.read_to_end(&mut body).unwrap();
    ended.expect("the bridge must report EOF while stdin is open");
    assert_eq!(reply, READY);
    sent.expect("the remote port closed only its writing half");
    assert_eq!(body, b"last request");
    assert!(status.success());
}

/// A job's log reaches an app on another computer by both of its roads as the socket gives
/// it: over SSH (`stdio-bridge --mode joblog`) and over QUIC (its `OLO-JOBLOG` stream), the
/// app's ask handed on as the daemon reads one, and the daemon's first line and bytes back
/// whole, its escapes and its last unended line too. (ARMADA-HOST-8 B-1: Status ▸ Jobs
/// reads a remote host's job's output so; neither bridge knew the road.)
#[test]
fn a_jobs_log_crosses_both_bridges_whole() {
    use olo_armada_proto::job_log::{JOB_LOG_HEADER, JobLogAsk};
    let dir = test_dir::TestDir::new("joblog-bridge");
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let ask = JobLogAsk { job_id: "job-1".into(), tail_lines: Some(10), follow: false, resume: None };
    let asked = format!("{JOB_LOG_HEADER} {}\n", serde_json::to_string(&ask).unwrap());
    const ANSWER: &[u8] = b"{\"job\":null,\"from\":7}\n\x1b[31mred\x1b[0m\r\nprogress 50%\rprogress 100%\nlast";
    // (The daemon: each road's connection, its first line, and the log answered.)
    let served = std::thread::spawn(move || {
        (0..2)
            .map(|_| {
                let (conn, _) = daemon.accept().unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut line = String::new();
                BufReader::new(&conn).read_line(&mut line).unwrap();
                (&conn).write_all(ANSWER).unwrap();
                line
            })
            .collect::<Vec<_>>()
    });

    let mut ssh = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .args(["stdio-bridge", "--mode", "joblog", "--user", "sam", "--email", "sam@example.com", "--name", "Sam", "--sock"])
        .arg(&sock)
        .env("HOME", &*dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(ssh.stdin.take().unwrap(), "{}", serde_json::to_string(&ask).unwrap()).unwrap();
    let mut by_ssh = Vec::new();
    std::io::Read::read_to_end(&mut ssh.stdout.take().unwrap(), &mut by_ssh).unwrap();
    let _ = ssh.wait();
    assert_eq!(by_ssh, ANSWER, "over SSH: {:?}", String::from_utf8_lossy(&by_ssh));

    let mut quic = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .args(["quic-bridge", "--user", "sam", "--email", "sam@example.com", "--name", "Sam"])
        .env("HOME", &*dir)
        .env("OLO_ARMADA_SOCK", &sock)
        .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(quic.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&ready).expect("the bridge's handshake");
    let (port, pin, token) = (ready["port"].as_u64().unwrap() as u16, ready["cert_sha384"].as_str().unwrap().to_owned(), ready["token"].as_str().unwrap().to_owned());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let by_quic = rt.block_on(async {
        let (_endpoint, conn) = connected(port, pin).await;
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(format!("AUTH {token} {JOB_LOG_HEADER}\n{}\n", serde_json::to_string(&ask).unwrap()).as_bytes()).await.unwrap();
        let _ = send.finish();
        tokio::time::timeout(Duration::from_secs(10), recv.read_to_end(1 << 20)).await.expect("the log in time").unwrap()
    });
    drop(quic.stdin.take());
    let _ = quic.kill();
    let _ = quic.wait();
    assert_eq!(by_quic, ANSWER, "over QUIC: {:?}", String::from_utf8_lossy(&by_quic));
    assert_eq!(served.join().unwrap(), [asked.clone(), asked], "the daemon wasn't asked as its socket is");
}

async fn connected(port: u16, pin: String) -> (quinn::Endpoint, quinn::Connection) {
    connected_with(port, pin, None).await
}

async fn connected_with(port: u16, pin: String, transport: Option<quinn::TransportConfig>) -> (quinn::Endpoint, quinn::Connection) {
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(pin)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![olo_armada_proto::QUIC_ALPN.to_vec()];
    let crypto = olo_pqc::quic::client(tls).unwrap();
    // The scheduling test stops the client while the bridge queues two
    // 1 MiB replies. Leave room for both bursts and packet overhead so a
    // full loopback socket doesn't turn it into a retransmission test.
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let state = quinn::udp::UdpSocketState::new((&socket).into()).unwrap();
    state.set_recv_buffer_size((&socket).into(), 4 << 20).unwrap();
    let mut endpoint = quinn::Endpoint::new(quinn::EndpointConfig::default(), None, socket, Arc::new(quinn::TokioRuntime)).unwrap();
    let mut client = quinn::ClientConfig::new(Arc::new(crypto));
    if let Some(transport) = transport {
        client.transport_config(Arc::new(transport));
    }
    endpoint.set_default_client_config(client);
    let conn = endpoint.connect(([127, 0, 0, 1], port).into(), "olo-armadad").unwrap().await.expect("the QUIC handshake");
    (endpoint, conn)
}

#[test]
fn port_forward_bytes_and_identity_cross_both_bridges() {
    use olo_armada_proto::ports::{Open, READY, VERSION};
    use std::io::Read;
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let dir = test_dir::TestDir::within("ports", 107 - "/d.sock".len());
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let open = Open {
        version: VERSION,
        ticket: "app".into(),
        id: "demo".into(),
        revision: 2,
        user: olo_armada_proto::UserIdentity { handle: "ana".into(), email: String::new(), display_name: "Ana".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } },
    };
    const REQUEST: &[u8] = b"\0\xfeGET /\nAuthorization: demo\r\n\r\n";
    const RESPONSE: &[u8] = b"Set-Cookie: demo=1\r\n\r\n\0\xff";
    let served = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut conn, _) = daemon.accept().unwrap();
            conn.set_read_timeout(Some(HANG_GUARD)).unwrap();
            let mut reader = BufReader::new(&conn);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let opened: Open = serde_json::from_str(line.strip_prefix("PORT ").unwrap()).unwrap();
            assert_eq!((opened.user.handle.as_str(), opened.revision, opened.version), ("sam", 2, VERSION));
            (&conn).write_all(READY).unwrap();
            let mut bytes = vec![];
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, REQUEST);
            conn.write_all(RESPONSE).unwrap();
        }
    });
    let bridge = |mode| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .args(["bridge", mode, "--sock"])
            .arg(&sock)
            .env("HOME", &*dir)
            .env("OLO_ARMADA_STATE_DIR", &*dir)
            .env("OLO_ARMADA_SOCK", &sock)
            .env("XDG_RUNTIME_DIR", &*dir)
            .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
            .env_remove("OLO_ARMADA_KEY_FP")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(hello("sam", "sam@example.org", "Sam", None).as_bytes()).unwrap();
        child
    };
    let json = serde_json::to_string(&open).unwrap();
    let mut ssh = bridge("port");
    let mut input = ssh.stdin.take().unwrap();
    writeln!(input, "{json}").unwrap();
    input.write_all(REQUEST).unwrap();
    drop(input);
    let reply = ssh.wait_with_output().unwrap();
    assert!(reply.status.success());
    assert_eq!(reply.stdout, [READY, RESPONSE].concat());
    let mut quic = bridge("quic");
    let mut line = String::new();
    BufReader::new(quic.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let hello: serde_json::Value = serde_json::from_str(&line).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let (_endpoint, conn) = connected(hello["port"].as_u64().unwrap() as u16, hello["cert_sha384"].as_str().unwrap().to_owned()).await;
        let token = hello["token"].as_str().unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(format!("AUTH {token} PORT\n{json}\n").as_bytes()).await.unwrap();
        send.write_all(REQUEST).await.unwrap();
        send.finish().unwrap();
        let bytes = tokio::time::timeout(HANG_GUARD, recv.read_to_end(4096)).await.unwrap().unwrap();
        assert_eq!(bytes, [READY, RESPONSE].concat());
    });
    drop(quic.stdin.take());
    let _ = quic.wait();
    served.join().unwrap();
}

/// The bridge forwards only a version it understands. Its authenticated
/// person replaces the app's claim on both the channel and the answer.
#[test]
fn quick_answers_cross_the_quic_bridge_as_its_person() {
    use olo_armada_proto::{CallerContext, Request, RpcEnvelope, presence::Presenting, quick};
    let dir = test_dir::TestDir::within("quick", 107 - "/d.sock".len());
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .args(["bridge", "quic", "--sock"])
        .arg(&sock)
        .env("HOME", &*dir)
        .env("OLO_ARMADA_STATE_DIR", &*dir)
        .env("OLO_ARMADA_SOCK", &sock)
        .env("XDG_RUNTIME_DIR", &*dir)
        .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
        .env_remove("OLO_ARMADA_KEY_FP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    bridge.stdin.as_mut().unwrap().write_all(hello("sam", "sam@example.org", "Sam", None).as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(bridge.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let hello: serde_json::Value = serde_json::from_str(&line).unwrap();
    let served = std::thread::spawn(move || {
        for version in [Some(1), Some(0), Some(0), None] {
            let (mut conn, _) = daemon.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(75))).unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            if let Some(version) = version {
                let header: Presenting = serde_json::from_str(line.strip_prefix("PRESENT ").unwrap()).unwrap();
                assert_eq!(header.quick, version);
                assert_eq!(header.user.unwrap().handle, "sam");
                writeln!(conn, "{{\"push\":\"present\",\"data\":{{\"conn\":4}}}}").unwrap();
            } else if let Some(rest) = line.trim().strip_prefix("BRIDGE_RPC ") {
                let ident: olo_armada_proto::UserIdentity = serde_json::from_str(rest).unwrap();
                assert_eq!(ident.handle, "sam");
                writeln!(conn, "OK").unwrap();
                let mut rpc_line = String::new();
                BufReader::new(&conn).read_line(&mut rpc_line).unwrap();
                let rpc: RpcEnvelope = serde_json::from_str(&rpc_line).unwrap();
                assert!(matches!(rpc.request, Request::AnswerCurrent(quick::Answer { number: 8, .. })));
                writeln!(conn, "{}", serde_json::to_string(&olo_armada_proto::RpcReply::ok(rpc.id, olo_armada_proto::ResponseData::CurrentAnswer(quick::Status::Pending))).unwrap()).unwrap();
            } else {
                let rpc: RpcEnvelope = serde_json::from_str(&line).unwrap();
                assert_eq!(rpc.caller.user.unwrap().handle, "sam");
                assert!(matches!(rpc.request, Request::AnswerCurrent(quick::Answer { number: 8, .. })));
                writeln!(conn, "{}", serde_json::to_string(&olo_armada_proto::RpcReply::ok(rpc.id, olo_armada_proto::ResponseData::CurrentAnswer(quick::Status::Pending))).unwrap()).unwrap();
            }
        }
    });
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let (_endpoint, conn) = connected(hello["port"].as_u64().unwrap() as u16, hello["cert_sha384"].as_str().unwrap().to_owned()).await;
        let token = hello["token"].as_str().unwrap();
        let user = olo_armada_proto::UserIdentity { handle: "ana".into(), email: String::new(), display_name: "Ana".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        for quick in [1, 0, 2] {
            let line = serde_json::to_string(&Presenting { quick, user: Some(user.clone()), scoped_pty: true, ..Default::default() }).unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(format!("AUTH {token} PRESENT\n{line}\n").as_bytes()).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(75), recv.read_to_end(4096)).await.unwrap().unwrap();
            assert!(matches!(serde_json::from_slice(&reply), Ok(olo_armada_proto::ServerPush::Present { conn: 4 })));
            drop(send);
        }
        let request = Request::AnswerCurrent(quick::Answer {
            version: quick::VERSION,
            conn: 4,
            ticket: [0; 32],
            visit: 1,
            view_seq: 2,
            token: "offer".into(),
            number: 8,
            choice: quick::Choice::Pick { option: [1; 32] },
        });
        let line = RpcEnvelope { id: 7, caller: CallerContext { user: Some(user), ..Default::default() }, request }.line().unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(format!("AUTH {token} RPC\n{line}\n").as_bytes()).await.unwrap();
        send.finish().unwrap();
        let bytes = tokio::time::timeout(Duration::from_secs(75), recv.read_to_end(4096)).await.unwrap().unwrap();
        assert!(matches!(serde_json::from_slice::<olo_armada_proto::RpcReply>(&bytes).unwrap().data, Some(olo_armada_proto::ResponseData::CurrentAnswer(quick::Status::Pending))));
    });
    drop(bridge.stdin.take());
    let _ = bridge.wait();
    served.join().unwrap();
}

/// How long a test waits for what is to come: past it, something hung.
const HUNG: Duration = Duration::from_secs(75);

/// A QUIC bridge of `sam`'s to the daemon at `sock`, and what it said of itself as it was
/// ready. It ends with this.
struct QuicBridge(std::process::Child, serde_json::Value);

impl QuicBridge {
    fn start(dir: &std::path::Path, sock: &std::path::Path) -> QuicBridge {
        let child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .args(["bridge", "quic", "--sock"])
            .arg(sock)
            .env("HOME", dir)
            .env("OLO_ARMADA_STATE_DIR", dir)
            .env("OLO_ARMADA_SOCK", sock)
            .env("XDG_RUNTIME_DIR", dir)
            .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
            .env_remove("OLO_ARMADA_KEY_FP")
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // (Its own from here, so that it ends with this whatever fails next.)
        let mut bridge = QuicBridge(child, serde_json::Value::Null);
        bridge.0.stdin.as_mut().unwrap().write_all(hello("sam", "sam@example.org", "Sam", None).as_bytes()).unwrap();
        let out = bridge.0.stdout.take().unwrap();
        let (tx, ready) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(out).read_line(&mut line);
            let _ = tx.send(line);
        });
        bridge.1 = serde_json::from_str(&ready.recv_timeout(HUNG).expect("the bridge never said it was ready")).unwrap();
        bridge
    }

    fn token(&self) -> &str {
        self.1["token"].as_str().unwrap()
    }

    async fn connect(&self) -> (quinn::Endpoint, quinn::Connection) {
        let there = connected(self.1["port"].as_u64().unwrap() as u16, self.1["cert_sha384"].as_str().unwrap().to_owned());
        tokio::time::timeout(HUNG, there).await.expect("the bridge took no connection")
    }

    /// A stream of the app's own on `conn`, begun with `header`.
    async fn stream(&self, conn: &quinn::Connection, header: &str) -> (quinn::SendStream, quinn::RecvStream) {
        let begun = async {
            let (mut send, recv) = conn.open_bi().await.unwrap();
            send.write_all(format!("AUTH {} {header}", self.token()).as_bytes()).await.unwrap();
            (send, recv)
        };
        tokio::time::timeout(HUNG, begun).await.expect("the bridge took no stream")
    }

    /// The first line of its log that has `words`, or all it wrote there till it ended or
    /// [`HUNG`] had passed.
    fn logged(&mut self, words: &str) -> Result<String, String> {
        let log = BufReader::new(self.0.stderr.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || log.lines().map_while(Result::ok).try_for_each(|line| tx.send(line)));
        let deadline = Instant::now() + HUNG;
        let mut all = String::new();
        while let Ok(line) = lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if line.contains(words) {
                return Ok(line);
            }
            all = all + &line + "\n";
        }
        Err(all)
    }
}

impl Drop for QuicBridge {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The next connection a bridge makes to the daemon, no wait on it past [`HUNG`], and its
/// first line read. (A bridge's requests are said yes to, and the first of them read.)
fn accepted(daemon: &std::os::unix::net::UnixListener) -> (std::os::unix::net::UnixStream, String) {
    daemon.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + HUNG;
    let conn = loop {
        match daemon.accept() {
            Ok((conn, _)) => break conn,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("the bridge never reached the daemon: {e}"),
        }
    };
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(HUNG)).unwrap();
    conn.set_write_timeout(Some(HUNG)).unwrap();
    let mut said = BufReader::new(&conn);
    let mut first = String::new();
    said.read_line(&mut first).unwrap();
    if first.starts_with("BRIDGE_RPC ") {
        (&conn).write_all(b"OK\n").unwrap();
        said.read_line(&mut first).unwrap();
    }
    drop(said);
    (conn, first)
}

/// Opens a stream for each of `asked` (its header and how many bytes the daemon says on it),
/// has them all wait in the bridge together, the first there first, and then reads them.
/// How many bytes of the first had come once the others were whole.
fn come_before_the_rest(name: &str, asked: &[(String, usize)]) -> usize {
    use std::os::fd::AsRawFd as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = test_dir::TestDir::within(name, 107 - "/d.sock".len());
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let bridge = QuicBridge::start(&dir, &sock);
    // Check the streams after each driver turn. A batch of turns can
    // deliver the answer and most of the remaining terminal output
    // before either reader gets to run.
    let rt = tokio::runtime::Builder::new_current_thread().event_interval(1).enable_all().build().unwrap();
    rt.block_on(async {
        let (_endpoint, conn) = bridge.connect().await;
        let mut streams = Vec::new();
        for (header, bytes) in asked {
            let (send, recv) = bridge.stream(&conn, header).await;
            // (Each reaches the daemon before the next is opened, so that they are told apart.)
            let accepting = daemon.try_clone().unwrap();
            let (said, _) = tokio::task::spawn_blocking(move || accepted(&accepting)).await.unwrap();
            streams.push((send, recv, said, *bytes));
        }
        // (Nothing here is read or acknowledged while this thread waits, so the bridge can send
        // no more than a first few packets: the rest waits in the bridge.)
        let deadline = Instant::now() + HUNG;
        for (_, _, conn, bytes) in &streams {
            let mut said = vec![b'x'; *bytes];
            said[bytes - 1] = b'\n';
            (&*conn).write_all(&said).unwrap();
            loop {
                let mut unread: libc::c_int = 0;
                // SAFETY: SIOCOUTQ writes the bytes its reader hasn't taken yet to one int.
                assert_eq!(unsafe { libc::ioctl(conn.as_raw_fd(), libc::TIOCOUTQ, &mut unread) }, 0);
                if unread == 0 {
                    break;
                }
                assert!(Instant::now() < deadline, "the bridge took {unread} bytes too few");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let first_came = AtomicUsize::new(0);
        let read = async |recv: &mut quinn::RecvStream, bytes: usize, count: &AtomicUsize| {
            while count.load(Ordering::Relaxed) < bytes {
                let chunk = tokio::time::timeout(HUNG, recv.read_chunk(usize::MAX, true)).await.unwrap().unwrap().expect("a stream ended early");
                count.fetch_add(chunk.bytes.len(), Ordering::Relaxed);
            }
        };
        let [(_, first, _, bytes), rest @ ..] = &mut streams[..] else { panic!("nothing asked") };
        let ahead = async {
            // (Each has come whole once it is read, whichever is read first.)
            for (_, recv, _, bytes) in rest {
                read(recv, *bytes, &AtomicUsize::new(0)).await;
            }
            first_came.load(Ordering::Relaxed)
        };
        // Count even the terminal bytes ready in the same turn as the answer.
        let ((), before) = tokio::join!(biased; read(first, *bytes, &first_came), ahead);
        before
    })
}

/// Where the link can't carry all of a terminal's flood, an answer and the word that the
/// app's keys can be used go ahead of what is left of it, and a file and a job's last lines
/// take turns with it. (In turn with the flood, the screen that ends it took twice as long to
/// come; behind it, the app gave up the keys and the job's lines after 15 seconds, and the
/// daemon the file after 60.)
#[test]
fn a_terminals_flood_holds_back_nothing_an_app_waits_for() {
    use olo_armada_proto::job_log::{JOB_LOG_HEADER, JobLogAsk};
    const EACH: usize = 1 << 20;
    let flood = || ("PRESENT\n{}\n".to_owned(), EACH);
    let before = come_before_the_rest("ahead", &[flood(), ("RPC\n{\"id\":1}\n".into(), EACH), (format!("KEYS {}\n", olo_armada_proto::new_id()), 40)]);
    assert!(before < EACH / 2, "{before} bytes of the flood came before 1 MiB of an answer and the keys");

    let log = serde_json::to_string(&JobLogAsk { job_id: "job-1".into(), tail_lines: None, follow: false, resume: None }).unwrap();
    let file = serde_json::json!({ "ask": { "do": "get", "tree_id": "t", "item_id": "i" } });
    let before = come_before_the_rest("turns", &[flood(), (format!("{JOB_LOG_HEADER}\n{log}\n"), 40), (format!("{}\n{file}\n", olo_armada_proto::files::FILES_HEADER), 40)]);
    assert!(before < EACH / 2, "{before} bytes of the flood came before a job's last lines and a file");
}

/// An app that no longer takes what the host says, its own half of the stream still open and
/// the host quiet: the daemon's channel ends, and the bridge's log has why. (The daemon kept
/// it, and the person as here, for as long as the app had the other half open: at first
/// whatever was said, and then till something was.)
#[test]
fn a_presence_channel_ends_with_the_half_the_host_says_things_on() {
    let dir = test_dir::TestDir::within("half", 107 - "/d.sock".len());
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let mut bridge = QuicBridge::start(&dir, &sock);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let (_endpoint, conn) = bridge.connect().await;
        let (send, mut recv) = bridge.stream(&conn, "PRESENT\n{}\n").await;
        let ended = tokio::task::spawn_blocking(move || {
            let (mut conn, _) = accepted(&daemon);
            conn.write_all(b"{\"push\":\"slots_changed\"}\n").unwrap();
            // (Nothing more is said on it.)
            std::io::Read::read(&mut conn, &mut [0])
        });
        tokio::time::timeout(HUNG, recv.read_chunk(usize::MAX, true)).await.unwrap().unwrap().expect("the host's word never came");
        recv.stop(7u32.into()).unwrap();
        assert!(matches!(ended.await.unwrap(), Ok(0)), "the daemon's channel outlived the app's");
        drop(send);
    });
    let why = bridge.logged("presence stream").unwrap_or_else(|log| panic!("the bridge didn't say why: {log}"));
    assert!(why.contains("error 7"), "{why}");
}

/// A bridge from before separate output ignores the extra offer word.
/// A new bridge with an older daemon forwards the very first push intact.
#[test]
fn a_terminal_offer_keeps_the_first_line_from_an_older_daemon() {
    let dir = test_dir::TestDir::within("present", 107 - "/d.sock".len());
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let bridge = QuicBridge::start(&dir, &sock);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let (_endpoint, conn) = bridge.connect().await;
        let (mut send, mut recv) = bridge.stream(&conn, "PRESENT PTY_OUT_1\n{\"scoped_pty\":true}\n").await;
        let old = tokio::task::spawn_blocking(move || {
            let (mut unix, header) = accepted(&daemon);
            let header: olo_armada_proto::presence::Presenting = serde_json::from_str(header.strip_prefix("PRESENT ").unwrap()).unwrap();
            assert_eq!(header.user.unwrap().handle, "sam");
            unix.write_all(b"{\"push\":\"present\",\"data\":{\"conn\":42}}\n").unwrap();
            let mut reply = String::new();
            BufReader::new(unix).read_line(&mut reply).unwrap();
            assert_eq!(reply, "{\"says\":\"place\",\"place\":{}}\n");
        });
        tokio::time::timeout(HUNG, async {
            let mut line = String::new();
            tokio::io::AsyncBufReadExt::read_line(&mut tokio::io::BufReader::new(&mut recv), &mut line).await.unwrap();
            assert_eq!(line, "{\"push\":\"present\",\"data\":{\"conn\":42}}\n");
            send.write_all(b"{\"says\":\"place\",\"place\":{}}\n").await.unwrap();
            old.await.unwrap();
        })
        .await
        .expect("old presence channel stalled");
    });
}

/// One viewer stops reading its terminal. Another sees the end of a
/// burst larger than the QUIC window and daemon queue together. A
/// third joins before the first resumes and recovers by its numbered gap.
#[test]
#[ignore = "a private daemon, shell and loopback QUIC bridge"]
fn a_stalled_terminal_leaves_room_for_the_roster_on_the_same_channel() {
    use olo_armada_proto::{Request, ResponseData, RpcReply, ServerPush, presence::Presenting};
    use std::os::unix::fs::DirBuilderExt as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader as Input};

    struct App {
        send: quinn::SendStream,
        reader: Input<quinn::RecvStream>,
        output: Option<Input<quinn::RecvStream>>,
        id: u64,
        read: usize,
    }

    impl App {
        async fn open(bridge: &QuicBridge, conn: &quinn::Connection, separate: bool) -> Self {
            let header = Presenting { wire: olo_armada_proto::WIRE_LEVEL, scoped_pty: true, ..Default::default() };
            let offer = if separate { " PTY_OUT_1" } else { "" };
            let (send, mut recv) = bridge.stream(conn, &format!("PRESENT{offer}\n{}\n", serde_json::to_string(&header).unwrap())).await;
            let output = if separate {
                assert_eq!(recv.read_u8().await.unwrap(), b'+', "bridge did not accept separate terminal output");
                let id = send.id().index();
                // A wrong credential, a different channel or a repeated
                // request must not consume this viewer's output.
                let (mut bad, mut denied) = conn.open_bi().await.unwrap();
                bad.write_all(format!("AUTH wrong PTY_OUT_1 {id}\n").as_bytes()).await.unwrap();
                assert!(String::from_utf8(denied.read_to_end(128).await.unwrap()).unwrap().contains("unauthorized"));
                let (_wrong, mut refused) = bridge.stream(conn, &format!("PTY_OUT_1 {}\n", id + 1)).await;
                assert!(refused.read_to_end(128).await.unwrap().is_empty());
                let (mut request, data) = bridge.stream(conn, &format!("PTY_OUT_1 {id}\n")).await;
                request.finish().unwrap();
                // Readiness for this viewer proves the request reached the bridge.
                Some(Input::new(data))
            } else {
                None
            };
            let mut app = App { send, reader: Input::new(recv), output, id: 0, read: 0 };
            let ServerPush::Present { conn: number } = app.next(false).await else { panic!("missing the channel number") };
            app.id = number;
            if separate {
                let (_duplicate, mut refused) = bridge.stream(conn, &format!("PTY_OUT_1 {}\n", app.send.id().index())).await;
                assert!(refused.read_to_end(128).await.unwrap().is_empty());
            }
            app
        }

        async fn next(&mut self, output: bool) -> ServerPush {
            let mut line = String::new();
            let reader = if output { self.output.as_mut().unwrap() } else { &mut self.reader };
            self.read += reader.take(4 << 20).read_line(&mut line).await.unwrap();
            assert!(line.ends_with('\n'), "incomplete push");
            serde_json::from_str(&line).unwrap()
        }
    }

    async fn rpc(bridge: &QuicBridge, conn: &quinn::Connection, request: Request) -> ResponseData {
        let ask = serde_json::json!({ "id": 9, "caller": {}, "request": request });
        let (mut send, recv) = bridge.stream(conn, &format!("RPC\n{ask}\n")).await;
        send.finish().unwrap();
        let mut row = String::new();
        Input::new(recv).take(16 << 20).read_line(&mut row).await.unwrap();
        let reply: RpcReply = serde_json::from_str(&row).unwrap();
        assert!(reply.ok, "private RPC failed: {:?}", reply.error);
        reply.data.unwrap_or(ResponseData::Ok)
    }

    async fn observe(bridge: &QuicBridge) {
        let mut transport = quinn::TransportConfig::default();
        transport.stream_receive_window(quinn::VarInt::from_u32(8 << 20));
        transport.receive_window(quinn::VarInt::from_u32(32 << 20));
        let (_endpoint, conn) = connected_with(bridge.1["port"].as_u64().unwrap() as u16, bridge.1["cert_sha384"].as_str().unwrap().to_owned(), Some(transport)).await;
        let mut stalled = App::open(bridge, &conn, true).await;
        let mut other = App::open(bridge, &conn, false).await;
        let attach = |id, visit| Request::PtyAttach { tree_id: "site".into(), handle: "shell".into(), cols: 0, rows: 0, present: Some(id), view_seq: Some(visit) };
        let ResponseData::PtyAttached { pty_id, seq: Some(mut at), .. } = rpc(bridge, &conn, attach(stalled.id, 1)).await else { panic!("no terminal") };
        rpc(bridge, &conn, attach(other.id, 1)).await;
        let send = |text: &str| Request::PtyInput {
            tree_id: "site".into(),
            handle: "shell".into(),
            pty_id: Some(pty_id.clone()),
            bytes: format!("{text}\r").into_bytes(),
            writer: None,
            seq: 0,
            typed: true,
            keys: Vec::new(),
        };
        rpc(bridge, &conn, send("burst")).await;
        // The older reader offers no receipts and must still get the end.
        let mut tail = Vec::new();
        loop {
            if let ServerPush::PtyOutput { bytes, .. } = other.next(false).await {
                tail.extend(bytes);
                if tail.windows(8).any(|w| w == b"finished") {
                    break;
                }
                tail.drain(..tail.len().saturating_sub(8));
            }
        }
        let mut arrival = App::open(bridge, &conn, false).await;
        loop {
            match stalled.next(false).await {
                ServerPush::PresenceUpdated(people) if people.iter().flat_map(|p| &p.places).any(|place| place.conn == arrival.id) => break,
                ServerPush::PtyOutput { .. } => panic!("terminal data in front of a roster update"),
                _ => {}
            }
        }
        loop {
            if let ServerPush::PtyOutput { seq: Some(seq), .. } = stalled.next(true).await {
                if seq > at + 1 {
                    assert!(stalled.read > 1 << 20, "the queued prefix was lost");
                    let ResponseData::PtyAttached { seq: Some(latest), pty_id: same, .. } = rpc(bridge, &conn, attach(stalled.id, 2)).await else { panic!("refresh failed") };
                    assert!(latest >= seq && pty_id == same);
                    break;
                }
                assert_eq!(seq, at + 1);
                at = seq;
            }
        }
        rpc(bridge, &conn, send("again")).await;
        tail.clear();
        loop {
            if let ServerPush::PtyOutput { bytes, .. } = stalled.next(true).await {
                tail.extend(bytes);
                if tail.windows(6).any(|w| w == b"caught") {
                    break;
                }
                tail.drain(..tail.len().saturating_sub(6));
            }
        }
        let gone = stalled.id;
        drop(stalled);
        loop {
            if let ServerPush::PresenceUpdated(people) = arrival.next(false).await
                && people.iter().flat_map(|p| &p.places).all(|place| place.conn != gone)
            {
                break;
            }
        }
    }

    let dir = test_dir::TestDir::new("control");
    let sock = dir.join("state/armadad.sock");
    for folder in ["home", "state", "run", "work", "tmp", "agents"] {
        std::fs::DirBuilder::new().mode(0o700).create(dir.join(folder)).unwrap();
    }
    let work = dir.join("work");
    let command = |bin: &str| {
        let mut cmd = Command::new(bin);
        cmd.env_clear()
            .current_dir(&work)
            .env("HOME", dir.join("home"))
            .env("USER", "sam")
            .env("LANG", "C.UTF-8")
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", dir.join("tmp"))
            .env("OLO_ARMADA_SOCK", &sock)
            .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("OLO_REX_AGENTS_DIR", dir.join("agents"))
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    };
    std::fs::write(work.join("burst"), format!("{:079}\n", 7).repeat(180_000)).unwrap();
    let daemon = command(env!("CARGO_BIN_EXE_olo-armadad")).arg("daemon").process_group(0).spawn().unwrap();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let until = Instant::now() + HUNG;
        while !sock.exists() {
            assert!(Instant::now() < until, "private daemon did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        let oa = |args: &[&str]| {
            let mut child = command(env!("CARGO_BIN_EXE_oa")).args(args).spawn().unwrap();
            assert!(test_child::wait(&mut child, until).success(), "oa {}", args[0]);
        };
        let folder = work.to_str().unwrap();
        oa(&["project", "create", "site", "--folder", folder]);
        let shell = r#"while read -r q; do case "$q" in burst) /bin/cat burst; echo finished;; again) echo caught;; esac; done"#;
        oa(&["agent", "add", "site", "shell", "--cli", "command", "--cwd", folder, "--start", "--", "/bin/sh", "-c", shell]);
        let bridge = QuicBridge::start(&dir, &sock);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async {
            tokio::time::timeout(until.saturating_duration_since(Instant::now()), observe(&bridge)).await.expect("private roster or terminal stalled");
        });
        oa(&["stop", "site", "shell"]);
    }));
    stop_daemon(daemon);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn helm_preview_bridges_stamp_the_operator_and_preserve_the_watch() {
    use olo_armada_proto::helm_preview::{HELM_PREVIEW_HEADER, Reply, Request};
    const GUARD: Duration = Duration::from_secs(30);
    let dir = test_dir::TestDir::within("preview", 107 - "/d.sock".len());
    let sock = dir.join("d.sock");
    let daemon = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let served = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut socket, _) = daemon.accept().unwrap();
            socket.set_read_timeout(Some(GUARD)).unwrap();
            let mut input = BufReader::new(&socket).lines();
            let header = input.next().unwrap().unwrap();
            let user: olo_armada_proto::UserIdentity =
                serde_json::from_str(header.strip_prefix("HELM_PREVIEW ").unwrap()).unwrap();
            assert_eq!(user.handle, "sam");
            let watch: Request = serde_json::from_str(&input.next().unwrap().unwrap()).unwrap();
            assert!(matches!(watch, Request::Watch { watch: 9, tiles } if tiles.is_empty()));
            socket
                .write_all(&Reply::Watching { watch: 9 }.encode().unwrap())
                .unwrap();
        }
    });
    let start = |mode| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .args(["bridge", mode, "--sock"])
            .arg(&sock)
            .env("HOME", &*dir)
            .env("XDG_RUNTIME_DIR", &*dir)
            .env("OLO_ARMADA_STATE_DIR", &*dir)
            .env("OLO_ARMADA_SOCK", &sock)
            .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
            .env_remove("OLO_ARMADA_KEY_FP")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(hello("sam", "sam@example.org", "Sam", None).as_bytes())
            .unwrap();
        child
    };
    let request = serde_json::to_string(&Request::Watch {
        watch: 9,
        tiles: vec![],
    })
    .unwrap();
    let body = format!("{{\"handle\":\"other\"}}\n{request}\n");
    let expected = Reply::Watching { watch: 9 }.encode().unwrap();
    let mut ssh = start("helm-preview");
    ssh.stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert_eq!(ssh.wait_with_output().unwrap().stdout, expected);
    let mut quic = start("quic");
    let ready: serde_json::Value = serde_json::from_str(
        &BufReader::new(quic.stdout.take().unwrap())
            .lines()
            .next()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (_endpoint, conn) = connected(
                ready["port"].as_u64().unwrap() as u16,
                ready["cert_sha384"].as_str().unwrap().to_owned(),
            )
            .await;
            let token = ready["token"].as_str().unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(format!("AUTH {token} {HELM_PREVIEW_HEADER}\n{body}").as_bytes())
                .await
                .unwrap();
            send.finish().unwrap();
            assert_eq!(
                tokio::time::timeout(GUARD, recv.read_to_end(4096))
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
        });
    drop(quic.stdin.take());
    quic.wait().unwrap();
    served.join().unwrap();
}

/// When talking to an older daemon that does not understand `BRIDGE_RPC` (returning
/// `invalid_json`), `bridge rpc` transparently falls back to legacy per-request stamped
/// `RpcEnvelope` forwarding and stamps the verified identity on every request.
#[test]
fn a_bridge_falls_back_when_an_older_daemon_rejects_bridge_rpc() {
    use olo_armada_proto::{AuthLevel, CallerContext, Request, RpcEnvelope, UserIdentity};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = tempfile::Builder::new().prefix("q").rand_bytes(4).tempdir_in(std::env::temp_dir()).unwrap();
    let dir_fd = std::fs::File::open(dir.path()).unwrap();
    let bind_sock = std::path::PathBuf::from(format!("/proc/self/fd/{}/d.sock", dir_fd.as_raw_fd()));
    let daemon = UnixListener::bind(&bind_sock).unwrap();
    daemon.set_nonblocking(true).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .current_dir(dir.path())
        .args(["bridge", "rpc", "--sock", "d.sock"])
        .env("HOME", dir.path())
        .env_remove("OLO_ARMADA_KEY_FP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let accept_within = |listener: &UnixListener, child: &mut std::process::Child, budget: Duration| -> UnixStream {
        let deadline = std::time::Instant::now() + budget;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(status) = child.try_wait().unwrap() {
                        panic!("bridge child exited early before connecting: {status}");
                    }
                    assert!(std::time::Instant::now() < deadline, "timed out waiting for bridge connection");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("daemon accept failed: {e}"),
            }
        }
    };

    let ana = UserIdentity { handle: "ana".into(), email: "ana@example.com".into(), display_name: "Ana".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
    let env_line = |id: u64| RpcEnvelope { id, caller: CallerContext { user: Some(ana.clone()), ..Default::default() }, request: Request::TreeList }.line().unwrap();
    let mut app_in = child.stdin.take().unwrap();
    app_in.write_all(format!("{}{}\n{}\n", hello("sam", "sam@example.com", "Sam", Some("SHA256:samfp")), env_line(1), env_line(2)).as_bytes()).unwrap();
    let mut app_out = BufReader::new(child.stdout.take().unwrap());

    // First connection: bridge probes BRIDGE_RPC; mock older daemon refuses with invalid_json.
    let probe = accept_within(&daemon, &mut child, Duration::from_secs(10));
    probe.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut probe_line = String::new();
    BufReader::new(probe.try_clone().unwrap()).read_line(&mut probe_line).unwrap();
    assert!(probe_line.starts_with("BRIDGE_RPC "), "expected BRIDGE_RPC probe: {probe_line}");
    writeln!(&probe, "{{\"id\":0,\"ok\":false,\"error\":\"invalid_json\"}}").unwrap();
    drop(probe);

    // Subsequent requests arrive stamped via legacy per-request envelopes.
    for id in [1u64, 2] {
        let conn = accept_within(&daemon, &mut child, Duration::from_secs(10));
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut req_line = String::new();
        BufReader::new(conn.try_clone().unwrap()).read_line(&mut req_line).unwrap();
        let asked: RpcEnvelope = serde_json::from_str(&req_line).unwrap();
        assert_eq!(asked.id, id);
        let user = asked.caller.user.as_ref().map(|u| (u.handle.as_str(), &u.auth_level));
        assert_eq!(user, Some(("sam", &AuthLevel::VerifiedKey { fingerprint: "SHA256:samfp".into() })));
        writeln!(&conn, "{{\"id\":{id},\"ok\":true}}").unwrap();
        let mut out_line = String::new();
        app_out.read_line(&mut out_line).unwrap();
        assert!(out_line.contains("\"ok\":true"), "fallback reply failed: {out_line}");
    }

    drop(app_in);
    let _ = child.kill();
    let _ = child.wait();
    drop(dir_fd);
}

/// Real-daemon `BRIDGE_RPC` security & persistence enforcement:
/// - Trusted operator peer enters `BRIDGE_RPC` with `VerifiedKey` -> `OK`, runs multiple RPCs
///   on one socket, and overwrites any spoofed `caller.user` inside the raw JSON envelope.
/// - `BRIDGE_RPC` claiming `LocalPeer` is refused (`forbidden`).
/// - Smuggled protocol headers (`PRESENT`, `SUBSCRIBE_PUSH`, `PORT`, `BRIDGE_RPC`) sent after
///   entering `BRIDGE_RPC` are rejected as `invalid_json`, never upgrading the stream.
/// - `BRIDGE_RPC` sent over an agent's own socket (`$OLO_ARMADA_SOCK`) is refused (`forbidden`).
#[test]
fn bridge_rpc_enforces_identity_stamping_and_refuses_untrusted_peers_and_smuggling() {
    use olo_armada_proto::{AgentManifest, AuthLevel, CallerContext, CliKind, Request, RpcEnvelope, UserIdentity};
    use std::os::unix::fs::DirBuilderExt as _;
    use std::os::unix::net::UnixStream;

    let dir = test_dir::TestDir::new("bridge-sec");
    let home = dir.join("home");
    let state = dir.join("state");
    let runtime = dir.join("rt");
    for d in [&home, &state, &runtime] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
    }
    let sock = state.join("armadad.sock");
    let daemon = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .arg("daemon")
        .process_group(0)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("USER", "olo-sec")
        .env("OLO_ARMADA_STATE_DIR", &state)
        .env("OLO_ARMADA_SOCK", &sock)
        .env("XDG_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let by = Instant::now() + HUNG;
        while !sock.exists() {
            assert!(Instant::now() < by, "daemon socket did not appear");
            std::thread::sleep(Duration::from_millis(50));
        }
        let local_user = UserIdentity { handle: "olo-sec".into(), email: String::new(), display_name: "Sec".into(), auth_level: AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } } };
        while !olo_armadad::server::unix_rpc(&sock, &RpcEnvelope { id: 1, caller: CallerContext { user: Some(local_user.clone()), ..Default::default() }, request: Request::DaemonStatus })
            .is_ok_and(|r| r.ok)
        {
            assert!(Instant::now() < by, "daemon never answered DaemonStatus");
            std::thread::sleep(Duration::from_millis(50));
        }

        // 1. BRIDGE_RPC claiming LocalPeer, empty/control/long VerifiedKey, mismatched
        //    ClaimedHandle, or sent on line 2 after an ordinary RPC MUST be refused (`forbidden`).
        let bad_identities = [
            local_user.clone(),
            UserIdentity { handle: "sam".into(), email: "sam@example.com".into(), display_name: "Sam".into(), auth_level: AuthLevel::VerifiedKey { fingerprint: "   ".into() } },
            UserIdentity { handle: "sam".into(), email: "sam@example.com".into(), display_name: "Sam".into(), auth_level: AuthLevel::VerifiedKey { fingerprint: "SHA256:bad\x07key".into() } },
            UserIdentity { handle: "sam".into(), email: "sam@example.com".into(), display_name: "Sam".into(), auth_level: AuthLevel::VerifiedKey { fingerprint: "x".repeat(257) } },
            UserIdentity {
                handle: "sam".into(),
                email: "sam@example.com".into(),
                display_name: "Sam".into(),
                auth_level: AuthLevel::ClaimedHandle { handle: "other".into(), email: "sam@example.com".into() },
            },
        ];
        for bad in &bad_identities {
            let mut s = UnixStream::connect(&sock).unwrap();
            s.set_read_timeout(Some(HUNG)).unwrap();
            writeln!(s, "BRIDGE_RPC {}", serde_json::to_string(bad).unwrap()).unwrap();
            let mut resp = String::new();
            BufReader::new(s).read_line(&mut resp).unwrap();
            assert!(resp.contains("forbidden"), "BRIDGE_RPC with invalid identity must be refused: {resp}");
        }
        {
            let valid_sam =
                UserIdentity { handle: "sam".into(), email: "sam@example.com".into(), display_name: "Sam".into(), auth_level: AuthLevel::VerifiedKey { fingerprint: "SHA256:samkey".into() } };
            let mut s = UnixStream::connect(&sock).unwrap();
            s.set_read_timeout(Some(HUNG)).unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let first = RpcEnvelope { id: 1, caller: CallerContext { user: Some(local_user.clone()), ..Default::default() }, request: Request::DaemonStatus }.line().unwrap();
            writeln!(s, "{first}").unwrap();
            let mut ans = String::new();
            r.read_line(&mut ans).unwrap();
            assert!(ans.contains("\"ok\":true"), "first normal RPC should succeed: {ans}");
            writeln!(s, "BRIDGE_RPC {}", serde_json::to_string(&valid_sam).unwrap()).unwrap();
            let mut second_line = String::new();
            r.read_line(&mut second_line).unwrap();
            assert!(second_line.contains("forbidden"), "BRIDGE_RPC on line 2 after an RPC must be refused: {second_line}");
        }

        // 2. Valid BRIDGE_RPC with VerifiedKey -> OK; spoofed caller.user overwritten; smuggled
        //    headers after handshake rejected as invalid_json.
        {
            let sam = UserIdentity { handle: "sam".into(), email: "sam@example.com".into(), display_name: "Sam".into(), auth_level: AuthLevel::VerifiedKey { fingerprint: "SHA256:samkey".into() } };
            let evil = UserIdentity { handle: "evil".into(), email: "evil@example.com".into(), display_name: "Evil".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
            let mut s = UnixStream::connect(&sock).unwrap();
            s.set_read_timeout(Some(HUNG)).unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            writeln!(s, "BRIDGE_RPC {}", serde_json::to_string(&sam).unwrap()).unwrap();
            let mut ack = String::new();
            r.read_line(&mut ack).unwrap();
            assert_eq!(ack.trim(), "OK", "valid BRIDGE_RPC should return OK: {ack}");

            // Create a project via BRIDGE_RPC with spoofed `evil` caller in the JSON envelope,
            // then send a board item and verify `updated_by` is stamped as `sam`, never `evil`.
            let fixture_cwd = dir.to_str().unwrap_or("/").to_owned();
            let create = RpcEnvelope {
                id: 10,
                caller: CallerContext { user: Some(evil.clone()), ..Default::default() },
                request: Request::ProjectCreate { name: "secproj".into(), root_cwd: fixture_cwd.clone(), make_folder: false, accent: None },
            }
            .line()
            .unwrap();
            writeln!(s, "{create}").unwrap();
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let created: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(created["ok"], true, "ProjectCreate over BRIDGE_RPC failed: {line}");
            let tree_id = created["data"]["data"]["tree_id"].as_str().unwrap().to_owned();

            // Smuggled protocol headers inside BRIDGE_RPC mode MUST be rejected as invalid_json.
            for smuggled in ["SUBSCRIBE_PUSH", "PRESENT {}", "PORT {}", &format!("BRIDGE_RPC {}", serde_json::to_string(&sam).unwrap())] {
                writeln!(s, "{smuggled}").unwrap();
                let mut rej = String::new();
                r.read_line(&mut rej).unwrap();
                assert!(rej.contains("invalid_json"), "smuggled header `{smuggled}` was not rejected: {rej}");
            }

            // Stream still serves subsequent valid RPCs on the exact same connection, stamped as `sam`.
            let add_board = RpcEnvelope {
                id: 11,
                caller: CallerContext { user: Some(evil), ..Default::default() },
                request: Request::BoardAdd { tree_id: tree_id.clone(), section: olo_armada_proto::BoardSection::Doing, text: "check stamp".into(), owner: None },
            }
            .line()
            .unwrap();
            writeln!(s, "{add_board}").unwrap();
            let mut board_ans = String::new();
            r.read_line(&mut board_ans).unwrap();
            let board_val: serde_json::Value = serde_json::from_str(&board_ans).unwrap();
            assert_eq!(board_val["ok"], true, "BoardAdd over BRIDGE_RPC failed: {board_ans}");
            let entries = board_val["data"]["data"].as_array().unwrap();
            assert_eq!(entries[0]["updated_by"].as_str(), Some("sam"), "BRIDGE_RPC must overwrite spoofed caller.user with verified bridge identity: {board_ans}");

            // 3. Start an agent and verify BRIDGE_RPC is refused when the agent's own
            // process sends it on either its own $OLO_ARMADA_SOCK or the host's main socket.
            use std::os::unix::ffi::OsStrExt as _;
            let hex_bytes = |p: &std::path::Path| -> String {
                let mut out = String::with_capacity(p.as_os_str().as_bytes().len() * 2);
                for b in p.as_os_str().as_bytes() {
                    use std::fmt::Write as _;
                    let _ = write!(&mut out, "{b:02x}");
                }
                out
            };
            let probe_out = dir.join("agent_bridge_probe.txt");
            let sam_json = serde_json::to_string(&sam).unwrap();
            let probe_py = concat!(
                "import os, socket, sys\n",
                "def probe(path, follow_rpc):\n",
                "    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
                "    s.settimeout(int(sys.argv[4]))\n",
                "    s.connect(path)\n",
                "    s.sendall((sys.argv[1] + '\\n').encode())\n",
                "    if follow_rpc:\n",
                "        s.sendall(b'{\"id\":1,\"caller\":{},\"request\":{\"cmd\":\"daemon_status\"}}\\n')\n",
                "    data = s.recv(4096).decode('utf-8', 'replace').strip()\n",
                "    s.close()\n",
                "    return data or 'EOF'\n",
                "a = probe(os.environ['OLO_ARMADA_SOCK'], False)\n",
                "b = probe(bytes.fromhex(sys.argv[2]), True)\n",
                "out = bytes.fromhex(sys.argv[3])\n",
                "tmp = out + b'.tmp'\n",
                "with open(tmp, 'w') as f:\n",
                "    f.write(a + '\\n' + b + '\\n')\n",
                "os.replace(tmp, out)\n",
            )
            .to_owned();
            let mut m = AgentManifest::minimal(&tree_id, "worker", CliKind::Command, &fixture_cwd);
            m.flags = vec!["python3".into(), "-c".into(), probe_py, format!("BRIDGE_RPC {sam_json}"), hex_bytes(&sock), hex_bytes(&probe_out), HUNG.as_secs().to_string()];
            let upsert = RpcEnvelope { id: 12, caller: CallerContext::default(), request: Request::AgentUpsert { manifest: m, start_now: true } }.line().unwrap();
            writeln!(s, "{upsert}").unwrap();
            let mut up_ans = String::new();
            r.read_line(&mut up_ans).unwrap();
            assert!(up_ans.contains("\"ok\":true"), "AgentUpsert failed: {up_ans}");

            let by = Instant::now() + HUNG;
            let probe_lines = loop {
                if let Ok(text) = std::fs::read_to_string(&probe_out) {
                    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
                    if lines.len() >= 2 {
                        break lines;
                    }
                }
                assert!(Instant::now() < by, "agent BRIDGE_RPC probe never completed");
                std::thread::sleep(Duration::from_millis(50));
            };
            assert!(probe_lines[0].contains("forbidden"), "BRIDGE_RPC from agent on its own socket must be refused: {}", probe_lines[0]);
            assert!(
                probe_lines[1] == "EOF" || probe_lines[1].contains("forbidden") || probe_lines[1].contains("\"ok\":false"),
                "BRIDGE_RPC from agent on host people socket must be refused (never OK): {}",
                probe_lines[1]
            );
            assert!(!probe_lines[1].starts_with("OK"), "agent must never receive OK on host people socket: {}", probe_lines[1]);
        }
    }));

    stop_daemon(daemon);
    if let Err(e) = outcome {
        std::panic::resume_unwind(e);
    }
}

/// Verifies all three BRIDGE_RPC retry and handshake invariants across both stdio and QUIC
/// bridges:
/// 1. Handshake Ok(0) (daemon closes mid-handshake) returns an error without permanently
///    disabling BRIDGE_RPC for subsequent RPCs on the same bridge stream.
/// 2. Pre-write stale-socket detection reconnects cleanly when the daemon closes an idle
///    persistent socket (such as during a hot-upgrade).
/// 3. Once an RPC line has been written to a live socket, a daemon close before replying
///    returns `daemon_unreachable` and never replays the non-idempotent RPC.
#[test]
fn bridge_rpc_stale_reconnect_no_double_execute_and_handshake_eof() {
    use olo_armada_proto::{CallerContext, Request, RpcEnvelope, RpcReply};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use std::os::fd::AsRawFd as _;
    let dir = tempfile::Builder::new().prefix("q").rand_bytes(4).tempdir_in(std::env::temp_dir()).unwrap();
    let dir_fd = std::fs::File::open(dir.path()).unwrap();
    let bind_sock = std::path::PathBuf::from(format!("/proc/self/fd/{}/d.sock", dir_fd.as_raw_fd()));
    let listener = std::os::unix::net::UnixListener::bind(&bind_sock).unwrap();
    let bridge_handshakes = Arc::new(AtomicUsize::new(0));
    let id4_execs = Arc::new(AtomicUsize::new(0));
    let hs_srv = bridge_handshakes.clone();
    let exec_srv = id4_execs.clone();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();

    let serve = move || {
        for _round in 0..2 {
            // Conn 1: receive BRIDGE_RPC handshake, close immediately (Ok(0) EOF).
            {
                let conn = socket::accept(&listener, "the bridge to connect");
                let mut r = BufReader::new(&conn);
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                assert!(line.starts_with("BRIDGE_RPC "), "expected BRIDGE_RPC on conn 1, got {line:?}");
                hs_srv.fetch_add(1, Ordering::SeqCst);
                conn.shutdown(std::net::Shutdown::Both).unwrap();
            }
            // Conn 2: accept BRIDGE_RPC, serve RPC id=2, then close while idle (hot-upgrade).
            {
                let mut conn = socket::accept(&listener, "the bridge to connect");
                let mut r = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                assert!(line.starts_with("BRIDGE_RPC "), "expected BRIDGE_RPC on conn 2 after Ok(0), got {line:?}");
                hs_srv.fetch_add(1, Ordering::SeqCst);
                writeln!(conn, "OK").unwrap();
                let mut rpc_line = String::new();
                r.read_line(&mut rpc_line).unwrap();
                let env: RpcEnvelope = serde_json::from_str(rpc_line.trim()).unwrap();
                assert_eq!(env.id, 2);
                let reply = serde_json::to_string(&RpcReply::ok(2, olo_armada_proto::ResponseData::Ok)).unwrap();
                writeln!(conn, "{reply}").unwrap();
                // A concurrent fork can keep a copy open until exec. Shut down the
                // socket itself so the bridge sees EOF before it writes request 3.
                conn.shutdown(std::net::Shutdown::Both).unwrap();
                closed_tx.send(()).unwrap();
            }
            // Drop the reply to RPC 4. The next connection must carry RPC 5.
            // Closing the listener here would hide a retry behind a connection error.
            for expected in [3, 5] {
                let mut conn = socket::accept(&listener, "the bridge to reconnect");
                let mut r = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                assert!(line.starts_with("BRIDGE_RPC "), "expected BRIDGE_RPC before RPC {expected}, got {line:?}");
                hs_srv.fetch_add(1, Ordering::SeqCst);
                writeln!(conn, "OK").unwrap();
                let mut rpc = String::new();
                r.read_line(&mut rpc).unwrap();
                let env: RpcEnvelope = serde_json::from_str(rpc.trim()).unwrap();
                assert_eq!(env.id, expected, "unexpected RPC on reconnect");
                assert!(matches!(env.request, Request::DaemonStatus), "unexpected request on reconnect");
                let reply = serde_json::to_string(&RpcReply::ok(expected, olo_armada_proto::ResponseData::Ok)).unwrap();
                writeln!(conn, "{reply}").unwrap();
                if expected == 5 {
                    break;
                }

                let mut rpc4 = String::new();
                r.read_line(&mut rpc4).unwrap();
                let env4: RpcEnvelope = serde_json::from_str(rpc4.trim()).unwrap();
                assert_eq!(env4.id, 4);
                assert!(matches!(env4.request, Request::JobRerun { .. }));
                exec_srv.fetch_add(1, Ordering::SeqCst);
                conn.shutdown(std::net::Shutdown::Both).unwrap();
            }
        }
    };

    let req_line = |id: u64| {
        let request = if id == 4 { Request::JobRerun { job_id: "test-job".into() } } else { Request::DaemonStatus };
        RpcEnvelope { id, caller: CallerContext::default(), request }.line().unwrap()
    };

    // A partial reply can leave read_line waiting after the first byte arrives.
    // Give every read on the pipe the same deadline.
    struct Output(std::process::ChildStdout, Instant);
    impl std::io::Read for Output {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            socket::readable(&self.0, self.1.saturating_duration_since(Instant::now()), "the bridge's output");
            std::io::Read::read(&mut self.0, bytes)
        }
    }

    struct Bridge(std::process::Child);
    impl Drop for Bridge {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            if std::thread::panicking() {
                let _ = self.0.kill();
            }
            let status = test_child::wait(&mut self.0, Instant::now() + Duration::from_secs(5));
            if !std::thread::panicking() {
                assert!(status.success(), "bridge exited with {status}");
            }
        }
    }

    let start = |mode: &str| {
        let child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .current_dir(dir.path())
            .args(["bridge", mode, "--sock", "d.sock"])
            .env("HOME", dir.path())
            .env("OLO_ARMADA_STATE_DIR", dir.path())
            .env("OLO_ARMADA_SOCK", "d.sock")
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = Bridge(child);
        let stdout = BufReader::new(Output(child.0.stdout.take().unwrap(), Instant::now() + Duration::from_secs(30)));
        child.0.stdin.as_mut().unwrap().write_all(hello("sam", "sam@example.org", "Sam", Some("SHA256:samfp")).as_bytes()).unwrap();
        (child, stdout)
    };

    let stdio = || {
        let (mut child, mut stdout) = start("rpc");
        let mut stdin = child.0.stdin.take().unwrap();

        // RPC 1 hits handshake Ok(0) -> returns daemon_unreachable, does not disable BRIDGE_RPC.
        writeln!(stdin, "{}", req_line(1)).unwrap();
        stdin.flush().unwrap();
        let mut r1 = String::new();
        stdout.read_line(&mut r1).unwrap();
        let rep1: RpcReply = serde_json::from_str(r1.trim()).unwrap();
        assert!(!rep1.ok && rep1.id == 1 && rep1.error_code.as_deref() == Some("daemon_unreachable"), "expected daemon_unreachable on handshake EOF: {r1}");

        // RPC 2 opens BRIDGE_RPC cleanly and succeeds; server then closes idle socket.
        writeln!(stdin, "{}", req_line(2)).unwrap();
        stdin.flush().unwrap();
        let mut r2 = String::new();
        stdout.read_line(&mut r2).unwrap();
        let rep2: RpcReply = serde_json::from_str(r2.trim()).unwrap();
        assert!(rep2.ok && rep2.id == 2, "expected RPC 2 ok over BRIDGE_RPC after handshake EOF: {r2}");

        // Wait for the idle connection to shut down before issuing RPC 3.
        closed_rx.recv_timeout(Duration::from_secs(5)).expect("server closed idle socket");
        writeln!(stdin, "{}", req_line(3)).unwrap();
        stdin.flush().unwrap();
        let mut r3 = String::new();
        stdout.read_line(&mut r3).unwrap();
        let rep3: RpcReply = serde_json::from_str(r3.trim()).unwrap();
        assert!(rep3.ok && rep3.id == 3, "expected RPC 3 ok after pre-write stale-socket reconnect: {r3}");

        // RPC 4 is read by live server and dropped before replying -> daemon_unreachable, no replay.
        writeln!(stdin, "{}", req_line(4)).unwrap();
        stdin.flush().unwrap();
        let mut r4 = String::new();
        stdout.read_line(&mut r4).unwrap();
        let rep4: RpcReply = serde_json::from_str(r4.trim()).unwrap();
        assert!(!rep4.ok && rep4.id == 4 && rep4.error_code.as_deref() == Some("daemon_unreachable"), "expected daemon_unreachable when server drops mid-RPC: {r4}");

        writeln!(stdin, "{}", req_line(5)).unwrap();
        stdin.flush().unwrap();
        let mut r5 = String::new();
        stdout.read_line(&mut r5).unwrap();
        let rep5: RpcReply = serde_json::from_str(r5.trim()).unwrap();
        assert!(rep5.ok && rep5.id == 5, "expected RPC 5 after the lost reply: {r5}");
    };

    let quic = || {
        let (_child, mut stdout) = start("quic");
        let mut boot = String::new();
        stdout.read_line(&mut boot).unwrap();
        let ready: serde_json::Value = serde_json::from_str(&boot).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let exchange = async {
            use tokio::io::AsyncBufReadExt as _;
            let (_ep, conn) = connected(ready["port"].as_u64().unwrap() as u16, ready["cert_sha384"].as_str().unwrap().to_owned()).await;
            let token = ready["token"].as_str().unwrap();
            let (mut send, recv) = conn.open_bi().await.unwrap();
            let mut r = tokio::io::BufReader::new(recv);
            send.write_all(format!("AUTH {token} RPC\n").as_bytes()).await.unwrap();

            send.write_all(format!("{}\n", req_line(1)).as_bytes()).await.unwrap();
            let mut r1 = String::new();
            r.read_line(&mut r1).await.unwrap();
            let rep1: RpcReply = serde_json::from_str(r1.trim()).unwrap();
            assert!(!rep1.ok && rep1.id == 1 && rep1.error_code.as_deref() == Some("daemon_unreachable"), "QUIC RPC 1 handshake EOF: {r1}");

            send.write_all(format!("{}\n", req_line(2)).as_bytes()).await.unwrap();
            let mut r2 = String::new();
            r.read_line(&mut r2).await.unwrap();
            let rep2: RpcReply = serde_json::from_str(r2.trim()).unwrap();
            assert!(rep2.ok && rep2.id == 2, "QUIC RPC 2 over BRIDGE_RPC after handshake EOF: {r2}");

            closed_rx.recv_timeout(Duration::from_secs(5)).expect("server closed idle socket");
            send.write_all(format!("{}\n", req_line(3)).as_bytes()).await.unwrap();
            let mut r3 = String::new();
            r.read_line(&mut r3).await.unwrap();
            let rep3: RpcReply = serde_json::from_str(r3.trim()).unwrap();
            assert!(rep3.ok && rep3.id == 3, "QUIC RPC 3 after stale-socket reconnect: {r3}");

            send.write_all(format!("{}\n", req_line(4)).as_bytes()).await.unwrap();
            let mut r4 = String::new();
            r.read_line(&mut r4).await.unwrap();
            let rep4: RpcReply = serde_json::from_str(r4.trim()).unwrap();
            assert!(!rep4.ok && rep4.id == 4 && rep4.error_code.as_deref() == Some("daemon_unreachable"), "QUIC RPC 4 drop mid-RPC: {r4}");

            send.write_all(format!("{}\n", req_line(5)).as_bytes()).await.unwrap();
            let mut r5 = String::new();
            r.read_line(&mut r5).await.unwrap();
            let rep5: RpcReply = serde_json::from_str(r5.trim()).unwrap();
            assert!(rep5.ok && rep5.id == 5, "QUIC RPC 5 after the lost reply: {r5}");
            let _ = send.finish();
        };
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(30), exchange).await.expect("waiting for the QUIC bridge exchange") });
    };

    std::thread::scope(|scope| {
        scope.spawn(serve);
        stdio();
        assert_eq!(id4_execs.load(Ordering::SeqCst), 1, "stdio bridge must not replay RPC 4 after live write");
        quic();
    });
    assert_eq!(bridge_handshakes.load(Ordering::SeqCst), 8, "both bridges must keep using BRIDGE_RPC across all four connections");
    assert_eq!(id4_execs.load(Ordering::SeqCst), 2, "neither bridge may double-execute RPC 4");
}

/// Verifies that a truncated reply without a trailing newline on EOF is never forwarded as
/// malformed JSON into Armada's shared RPC stream, never replayed, and allows the next RPC
/// to reconnect cleanly across both stdio and QUIC bridges.
#[test]
fn bridge_rpc_rejects_truncated_reply_without_newline_on_both_transports() {
    use olo_armada_proto::{CallerContext, Request, RpcEnvelope, RpcReply};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use std::os::fd::AsRawFd as _;
    let dir = tempfile::Builder::new().prefix("t").rand_bytes(4).tempdir_in(std::env::temp_dir()).unwrap();
    let dir_fd = std::fs::File::open(dir.path()).unwrap();
    let bind_sock = std::path::PathBuf::from(format!("/proc/self/fd/{}/d.sock", dir_fd.as_raw_fd()));
    let listener = std::os::unix::net::UnixListener::bind(&bind_sock).unwrap();
    let trunc_execs = Arc::new(AtomicUsize::new(0));
    let exec_srv = trunc_execs.clone();

    let server = std::thread::spawn(move || {
        for _round in 0..2 {
            // Conn 1: acknowledge BRIDGE_RPC, read RPC id=10, emit partial JSON without '\n', close.
            {
                let (mut conn, _) = listener.accept().unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut r = BufReader::new(conn.try_clone().unwrap());
                let mut hs = String::new();
                r.read_line(&mut hs).unwrap();
                assert!(hs.starts_with("BRIDGE_RPC "));
                writeln!(conn, "OK").unwrap();
                let mut rpc = String::new();
                r.read_line(&mut rpc).unwrap();
                let env: RpcEnvelope = serde_json::from_str(rpc.trim()).unwrap();
                assert_eq!(env.id, 10);
                exec_srv.fetch_add(1, Ordering::SeqCst);
                conn.write_all(br#"{"id":10,"ok":true,"data":{"kind":"ok""#).unwrap();
                drop(r);
                drop(conn);
            }
            // Conn 2: next RPC id=11 reconnects cleanly and succeeds.
            {
                let (mut conn, _) = listener.accept().unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut r = BufReader::new(conn.try_clone().unwrap());
                let mut hs = String::new();
                r.read_line(&mut hs).unwrap();
                assert!(hs.starts_with("BRIDGE_RPC "));
                writeln!(conn, "OK").unwrap();
                let mut rpc = String::new();
                r.read_line(&mut rpc).unwrap();
                let env: RpcEnvelope = serde_json::from_str(rpc.trim()).unwrap();
                assert_eq!(env.id, 11);
                let reply = serde_json::to_string(&RpcReply::ok(11, olo_armada_proto::ResponseData::Ok)).unwrap();
                writeln!(conn, "{reply}").unwrap();
                drop(r);
                drop(conn);
            }
        }
    });

    let req_line = |id: u64| RpcEnvelope { id, caller: CallerContext::default(), request: Request::DaemonStatus }.line().unwrap();

    // Round 1: stdio bridge.
    {
        let mut child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .current_dir(dir.path())
            .args(["bridge", "rpc", "--sock", "d.sock"])
            .env("HOME", dir.path())
            .env("OLO_ARMADA_STATE_DIR", dir.path())
            .env("OLO_ARMADA_SOCK", "d.sock")
            .env("XDG_RUNTIME_DIR", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        stdin.write_all(hello("sam", "sam@example.org", "Sam", Some("SHA256:samfp")).as_bytes()).unwrap();

        writeln!(stdin, "{}", req_line(10)).unwrap();
        stdin.flush().unwrap();
        let mut r10 = String::new();
        stdout.read_line(&mut r10).unwrap();
        let rep10: RpcReply = serde_json::from_str(r10.trim()).expect("stdio reply must be valid JSON");
        assert!(!rep10.ok && rep10.id == 10 && rep10.error_code.as_deref() == Some("daemon_unreachable"), "unexpected stdio reply: {r10}");

        writeln!(stdin, "{}", req_line(11)).unwrap();
        stdin.flush().unwrap();
        let mut r11 = String::new();
        stdout.read_line(&mut r11).unwrap();
        let rep11: RpcReply = serde_json::from_str(r11.trim()).expect("stdio reconnect reply must be valid JSON");
        assert!(rep11.ok && rep11.id == 11, "unexpected stdio reconnect reply: {r11}");

        drop(stdin);
        assert!(child.wait().unwrap().success());
    }

    // Round 2: QUIC bridge.
    {
        let mut child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .current_dir(dir.path())
            .args(["bridge", "quic", "--sock", "d.sock"])
            .env("HOME", dir.path())
            .env("OLO_ARMADA_STATE_DIR", dir.path())
            .env("OLO_ARMADA_SOCK", "d.sock")
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("OLO_ARMADA_QUIC_BIND", "127.0.0.1:0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(hello("sam", "sam@example.org", "Sam", Some("SHA256:samfp")).as_bytes()).unwrap();
        let mut boot = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut boot).unwrap();
        let ready: serde_json::Value = serde_json::from_str(&boot).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            use tokio::io::AsyncBufReadExt as _;
            const HANG_GUARD: Duration = Duration::from_secs(30);
            let (_ep, conn) = connected(ready["port"].as_u64().unwrap() as u16, ready["cert_sha384"].as_str().unwrap().to_owned()).await;
            let token = ready["token"].as_str().unwrap();
            let (mut send, recv) = conn.open_bi().await.unwrap();
            let mut r = tokio::io::BufReader::new(recv);
            send.write_all(format!("AUTH {token} RPC\n").as_bytes()).await.unwrap();

            send.write_all(format!("{}\n", req_line(10)).as_bytes()).await.unwrap();
            let mut r10 = String::new();
            tokio::time::timeout(HANG_GUARD, r.read_line(&mut r10)).await.unwrap().unwrap();
            let rep10: RpcReply = serde_json::from_str(r10.trim()).expect("QUIC reply must be valid JSON");
            assert!(!rep10.ok && rep10.id == 10 && rep10.error_code.as_deref() == Some("daemon_unreachable"), "unexpected QUIC reply: {r10}");

            send.write_all(format!("{}\n", req_line(11)).as_bytes()).await.unwrap();
            let mut r11 = String::new();
            tokio::time::timeout(HANG_GUARD, r.read_line(&mut r11)).await.unwrap().unwrap();
            let rep11: RpcReply = serde_json::from_str(r11.trim()).expect("QUIC reconnect reply must be valid JSON");
            assert!(rep11.ok && rep11.id == 11, "unexpected QUIC reconnect reply: {r11}");
            let _ = send.finish();
        });
        drop(child.stdin.take());
        let _ = child.wait();
    }

    server.join().unwrap();
    assert_eq!(trunc_execs.load(Ordering::SeqCst), 2, "neither bridge may replay a truncated-reply RPC");
}
