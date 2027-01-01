//! Drive the installed bridge command in two real Rex terminals. Each
//! terminal runs this test again as a probe. It compares a synthetic value
//! in memory and reports only success or failure to the test driver.

#[path = "support/scratch.rs"]
mod scratch;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use olo_rex_link::vault::{Receipt, Server, Upload, upload};
use olo_secret_vault::{Change, Grant, Key, NewItem, Scope, Secret, Source, Vault, session_key};
use serde_json::{Value, json};
use zeroize::Zeroizing;

const REX: &str = "/usr/bin/rex";
const HELPER: &str = env!("CARGO_BIN_EXE_olo-rex-link");
const BRIDGE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/rex/src/bridge_olo.sh");
const HOST: &str = "test-host";
const SAMPLE: &str = "test value\nwith punctuation & spaces\n";
const PROBE: &str = "OLO_REX_VAULT_TEST_PROBE";
const DEADLINE: Duration = Duration::from_secs(10);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

struct Rig {
    root: PathBuf,
    socket: PathBuf,
    server: Child,
    _scratch: tempfile::TempDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

impl Rig {
    fn command(root: &Path, socket: &Path) -> Command {
        let mut cmd = Command::new(REX);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .env("HOME", root)
            .env("XDG_STATE_HOME", root)
            .env("XDG_RUNTIME_DIR", root)
            .env("REX_SERVER_SOCKET", socket)
            .env("OLO_REX_AGENTS_DIR", root.join("agents"))
            .current_dir(root)
            .args(["-S", &format!("unix://{}", socket.display()), "--autostart=false", "--timeout", "5s"]);
        cmd
    }

    fn start() -> Self {
        let (scratch, root) = scratch::new("vault");
        let socket = root.join("rex.sock");
        let server = Self::launch(&root, &socket);
        let mut rig = Self { root, socket, server, _scratch: scratch };
        rig.wait_ready();
        rig
    }

    fn launch(root: &Path, socket: &Path) -> Child {
        Self::command(root, socket)
            .args(["server", "run", "--listen", &format!("unix://{}", socket.display()), "--restore=false", "--state-dir"])
            .arg(root.join("state"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + DEADLINE;
        while UnixStream::connect(&self.socket).is_err() {
            assert!(self.server.try_wait().unwrap().is_none() && Instant::now() < deadline, "the test Rex server did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn restart(&mut self) {
        self.server.kill().unwrap();
        self.server.wait().unwrap();
        if self.socket.exists() {
            std::fs::remove_file(&self.socket).unwrap();
        }
        self.server = Self::launch(&self.root, &self.socket);
        self.wait_ready();
    }

    fn call(&self, method: &str, payload: Value) -> Value {
        let out = Self::command(&self.root, &self.socket).args(["api", "call", method, &payload.to_string()]).output().unwrap();
        assert!(out.status.success(), "the test Rex server rejected {method}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn pane(&self, name: &str) -> Pane {
        let ipc = self.root.join(name);
        let listen = UnixListener::bind(&ipc).unwrap();
        listen.set_nonblocking(true).unwrap();
        let session = self.call("session.create", json!({ "label": name }))["session_id"].as_str().unwrap().to_owned();
        let command = json!(["/bin/sh", "-c", "export OLO_REX_VAULT_TEST_PROBE=\"$1\"; exec \"$2\" --exact offline_access_follows_the_real_terminal", "probe", ipc, std::env::current_exe().unwrap()]);
        let created = self.call(
            "session.new_window",
            json!({
                "session_id": session, "window_label": name,
                "layout": { "block": { "flavor": "com.superlogical.terminal.shell", "options": { "command": command, "interactive": false } } }
            }),
        );
        let block = created["block_ids"][0].as_str().unwrap().to_owned();
        let deadline = Instant::now() + DEADLINE;
        let connection = loop {
            if let Ok((connection, _)) = listen.accept() {
                break connection;
            }
            assert!(Instant::now() < deadline, "the test terminal did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        connection.set_read_timeout(Some(DEADLINE)).unwrap();
        connection.set_write_timeout(Some(DEADLINE)).unwrap();
        Pane { session, block, connection }
    }

    fn send(&self, bytes: &[u8]) -> Output {
        let mut child = Command::new(HELPER)
            .arg("vault-sync")
            .env_clear()
            .env("HOME", &self.root)
            .env("REX_SERVER_SOCKET", &self.socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.stderr.windows(SAMPLE.len()).any(|w| w == SAMPLE.as_bytes()));
        output
    }

    fn sync(&self, upload: &Upload) -> Vec<u8> {
        assert!(!upload.bytes().windows(SAMPLE.len()).any(|w| w == SAMPLE.as_bytes()));
        let out = self.send(upload.bytes());
        assert!(out.status.success() && out.stderr.is_empty() && upload.accepted(&out.stdout), "missing authenticated receipt");
        out.stdout
    }
}

struct Pane {
    session: String,
    block: String,
    connection: UnixStream,
}

impl Pane {
    fn expect(&self, claim: &Pane, id: &str, outcome: &str) {
        let mut stream = &self.connection;
        writeln!(stream, "{}", json!({ "session": claim.session, "block": claim.block, "id": id, "outcome": outcome })).unwrap();
        let mut result = [0];
        stream.read_exact(&mut result).expect("the test terminal did not report its result");
        assert!(result == [1], "unexpected {outcome} result in the Rex terminal");
    }
}

fn probe(socket: &Path) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    for line in BufReader::new(stream.try_clone().unwrap()).lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let id = request["id"].as_str().unwrap();
        let outcome = request["outcome"].as_str().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(BRIDGE)
            .arg("vault")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", socket.parent().unwrap())
            .env("REX_SERVER_SOCKET", socket.with_file_name("rex.sock"))
            .env("REX_SESSION", request["session"].as_str().unwrap())
            .env("REX_BLOCK", request["block"].as_str().unwrap())
            .env("OLO_REX_LINK", HELPER);
        if matches!(outcome, "list" | "empty") {
            cmd.arg("list");
        } else {
            cmd.args(["read", id]);
        }
        if outcome == "file" {
            cmd.stdout(Stdio::null());
        }
        let out = cmd.output().unwrap();
        let ok = match outcome {
            "file" => out.status.code() == Some(2) && !out.stderr.windows(SAMPLE.len()).any(|w| w == SAMPLE.as_bytes()),
            "read" => out.status.success() && out.stderr.is_empty() && out.stdout == SAMPLE.as_bytes(),
            "deny" => out.status.code() == Some(69) && out.stdout.is_empty() && !out.stderr.windows(SAMPLE.len()).any(|w| w == SAMPLE.as_bytes()),
            "list" => {
                let rows = serde_json::from_slice::<Value>(&out.stdout).unwrap_or_default();
                out.status.success() && rows[0]["id"] == id && rows[0]["last_read_at"].is_u64() && !out.stdout.windows(SAMPLE.len()).any(|w| w == SAMPLE.as_bytes())
            }
            "empty" => out.status.success() && out.stdout == b"[]\n",
            _ => false,
        };
        stream.write_all(&[u8::from(ok)]).unwrap();
    }
}

#[test]
fn offline_access_follows_the_real_terminal() {
    if let Some(path) = std::env::var_os(PROBE) {
        return probe(Path::new(&path));
    }
    if !Path::new(REX).is_file() {
        eprintln!("skipped offline vault check because /usr/bin/rex is missing");
        return;
    }
    // The protected service belongs to the entire UID, even if the
    // test uses another home. Never contact a host's installed service.
    // SAFETY: geteuid has no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    for path in [format!("/etc/olo-rex-vault/{uid}"), format!("/var/lib/olo-rex-vault-{uid}"), format!("/var/lib/olo-rex-vault-floor-{uid}")] {
        if !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            eprintln!("skipped memory-only vault check on an account with a protected service");
            return;
        }
    }
    let mut rig = Rig::start();
    let status = rig.call("server.status", json!({}));
    let instance = status["instance_id"].as_str().unwrap();
    let server = || Server { socket: rig.socket.to_str(), instance_id: instance, pid: rig.server.id() };
    let first = rig.pane("first");
    let second = rig.pane("second");
    let vault = Vault::new(&rig.root.join("desktop"), "test", Key::generate().unwrap()).unwrap();
    let key = Key::generate().unwrap();
    let edit = |change| vault.apply(vault.snapshot().unwrap().revision, change, now(), &AtomicBool::new(false)).unwrap();
    let secret = || Secret::new(Zeroizing::new(SAMPLE.to_owned()));
    let added = edit(Change::Add(vec![
        NewItem { name: "linked".into(), source: Source::Passwords { vault: "vault".into(), item: "item".into(), field: "field".into() }, value: secret(), capability: Some(secret()) },
        NewItem { name: "custom".into(), source: Source::Custom, value: secret(), capability: None },
    ]));
    let id = &added.items[0].id;
    let scope = Scope::Session { host: HOST.into(), session: session_key(instance, &first.session).unwrap() };
    edit(Change::Share { ids: vec![id.clone()], grant: Grant { scope, until: None } });
    let initial = vault.replica(HOST, now()).unwrap();
    let wrong = upload(&initial, &key, Server { instance_id: "wrong", ..server() }).unwrap();
    assert!(!rig.send(wrong.bytes()).status.success());
    let original = upload(&initial, &key, server()).unwrap();
    let mut receipt = rig.sync(&original);
    assert!(!original.protected(&receipt));
    receipt[0] = 1;
    assert!(!original.accepted(&receipt));
    receipt[0] = 0;
    let equal = upload(&initial, &key, server()).unwrap();
    assert!(!equal.accepted(&receipt));
    rig.sync(&equal);

    // The desktop helper has exited. Supplying the first session's exact
    // block and session ID from the other terminal gives it no access.
    first.expect(&first, id, "read");
    first.expect(&first, id, "list");
    first.expect(&first, id, "file");
    second.expect(&second, id, "empty");
    second.expect(&first, id, "deny");
    let mut corrupt = original.bytes().to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(!rig.send(&corrupt).status.success());
    let other_key = upload(&initial, &Key::generate().unwrap(), server()).unwrap();
    assert!(!rig.send(other_key.bytes()).status.success());
    first.expect(&first, id, "read");

    let copy = || upload(&vault.replica_filtered(HOST, now(), false, true).unwrap(), &key, server()).unwrap();
    rig.sync(&copy());
    first.expect(&first, id, "read");
    edit(Change::Revoke { ids: vec![id.clone()], scope: None });
    rig.sync(&copy());
    let mut refused = rig.send(original.bytes()).stdout;
    let Some(Receipt::Conflict { revision, transaction }) = original.receipt(&refused) else { panic!("the stale update must return the host's version") };
    assert!(!original.accepted(&refused));
    assert!(equal.receipt(&refused).is_none(), "a refusal was accepted for another upload");
    let latest = vault.replica(HOST, now()).unwrap();
    assert_eq!((revision, transaction), (latest.revision(), latest.transaction()));
    refused[2] ^= 1;
    assert!(original.receipt(&refused).is_none());
    first.expect(&first, id, "deny");
    first.expect(&first, id, "empty");

    let custom = &added.items[1].id;
    let end = now() + 3;
    edit(Change::Share { ids: vec![custom.clone()], grant: Grant { scope: Scope::Host { host: HOST.into() }, until: Some(end) } });
    rig.sync(&copy());
    second.expect(&second, custom, "read");
    let deadline = Instant::now() + Duration::from_secs(5);
    while now() < end {
        assert!(Instant::now() < deadline, "the clock did not reach the grant deadline");
        std::thread::sleep(Duration::from_millis(25));
    }
    second.expect(&second, custom, "deny");
    first.expect(&first, custom, "empty");

    // A new Rex at the same path cannot inherit either the old broker
    // or a session grant. A fresh desktop sync restores the host grant.
    let scope = Scope::Session { host: HOST.into(), session: session_key(instance, &first.session).unwrap() };
    edit(Change::Share { ids: vec![id.clone()], grant: Grant { scope, until: None } });
    edit(Change::Share { ids: vec![custom.clone()], grant: Grant { scope: Scope::Host { host: HOST.into() }, until: None } });
    let active = vault.replica_filtered(HOST, now(), true, true).unwrap();
    let before = upload(&active, &key, server()).unwrap();
    rig.sync(&before);
    first.expect(&first, id, "read");
    drop((first, second));
    rig.restart();
    let next = rig.pane("new");
    next.expect(&next, custom, "deny");
    assert!(!rig.send(before.bytes()).status.success());
    let restarted = rig.call("server.status", json!({}));
    let target = Server { socket: rig.socket.to_str(), instance_id: restarted["instance_id"].as_str().unwrap(), pid: rig.server.id() };
    rig.sync(&upload(&active, &key, target).unwrap());
    next.expect(&next, custom, "read");
    next.expect(&next, id, "deny");
}

/// The protected broker's actual root bootstrap and privilege drop, in
/// a private filesystem, network, PID and UID namespace. The fixture
/// presents an inherited systemd listener and a disposable credential.
#[test]
#[ignore = "needs unprivileged user namespaces, subordinate UIDs and /usr/bin/rex"]
fn switching_storage_cannot_restore_a_revoked_grant() {
    // The UID map needs newuidmap's capabilities. When running an
    // exported test outside Jato, use the matching exported helper.
    // Cargo and the standalone test both run from crates/rex-link.
    let script = Path::new("tests/vault_service.py").canonicalize().expect("run from crates/rex-link");
    let bridge = Path::new("../../apps/rex/src/bridge_olo.sh").canonicalize().unwrap();
    let helper = std::env::var_os("OLO_TEST_BIN_DIR").map(|dir| PathBuf::from(dir).join("olo-rex-link")).unwrap_or_else(|| PathBuf::from(HELPER));
    let helper = helper.canonicalize().expect("export olo-rex-link with agents enabled and set OLO_TEST_BIN_DIR");
    let (_scratch, root) = scratch::new("vault-switch");
    let vault = Vault::new(&root.join("desktop"), "test", Key::generate().unwrap()).unwrap();
    let key = Key::generate().unwrap();
    let edit = |change| vault.apply(vault.snapshot().unwrap().revision, change, now(), &AtomicBool::new(false)).unwrap();
    let added = edit(Change::Add(vec![NewItem { name: "sample".into(), source: Source::Custom, value: Secret::new(Zeroizing::new(SAMPLE.to_owned())), capability: None }]));
    let id = &added.items[0].id;
    let mut child = Command::new("/usr/bin/unshare")
        .args(["--user", "--map-auto", "--map-root-user", "--mount", "--propagation", "private", "--net", "--pid", "--fork", "--mount-proc", "--kill-child"])
        .args(["--", "/usr/bin/python3", "-I"])
        .arg(script)
        .arg(helper)
        .arg(bridge)
        .arg(id)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut header = String::new();
    if BufReader::new(child.stdout.take().unwrap().take(1024)).read_line(&mut header).unwrap() == 0 {
        let status = child.wait().unwrap();
        panic!("The private service fixture quit before starting Rex ({status}). Check the user namespace and subordinate UID map.");
    }
    let server: Value = serde_json::from_str(&header).expect("the isolated Rex server did not publish its identity");
    let mut input = child.stdin.take().unwrap();
    let target = || Server { socket: server["socket"].as_str(), instance_id: server["instance"].as_str().unwrap(), pid: server["pid"].as_u64().unwrap() as u32 };
    for share in [true, false, true, false] {
        let ids = vec![id.clone()];
        edit(if share { Change::Share { ids, grant: Grant { scope: Scope::Host { host: HOST.into() }, until: None } } } else { Change::Revoke { ids, scope: None } });
        let copy = upload(&vault.replica(HOST, now()).unwrap(), &key, target()).unwrap();
        input.write_all(copy.bytes()).unwrap();
    }
    // A different history reaches the same numbers on this host.
    // Both empty copies need a conflict response, including the one
    // whose counter is ahead of the protected service after a restart.
    let other = Vault::new(&root.join("other"), "test", Key::generate().unwrap()).unwrap();
    for revision in 0..5 {
        let entry = NewItem { name: "private".into(), source: Source::Custom, value: Secret::new(Zeroizing::new(SAMPLE.to_owned())), capability: None };
        let snapshot = other.apply(revision, Change::Add(vec![entry]), now(), &AtomicBool::new(false)).unwrap();
        if snapshot.revision >= 4 {
            let copy = upload(&other.replica(HOST, now()).unwrap(), &key, target()).unwrap();
            input.write_all(copy.bytes()).unwrap();
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success(), "private service transition failed");
}
