//! End-to-end integration test of `olo-diskbackup-host` (serve, ctl, watch,
//! status, backup, list_dir, check_exists, restore, export_key, upgrade).
//!
//! Catches real wire-protocol, socket-permission, encryption, backup, restore,
//! watcher-streaming, and clean-upgrade-shutdown regressions without mocking
//! the service internals.

#![cfg(feature = "host-bin")]

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

use std::{
    fs,
    io::{BufRead as _, BufReader, Write as _},
    os::unix::{
        fs::PermissionsExt as _,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use olo_diskbackup::{
    Key,
    host::{Ask, ProbeStatus, RestoreEntry, VERSION, View},
};
use serde_json::Value;

const HANG_GUARD: Duration = Duration::from_secs(75);

struct ChildGuard(Child);

impl ChildGuard {
    fn expect_clean_exit(mut self) {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            if let Some(status) = self.0.try_wait().expect("wait for serve") {
                assert!(status.success(), "serve exit status: {status:?}");
                return;
            }
            assert!(Instant::now() < deadline, "serve hung during shutdown");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_olo-diskbackup-host")
}

fn run_ctl(data_dir: &Path, home: &Path, ask: &Ask) -> Output {
    let mut child = Command::new(bin())
        .arg("ctl")
        .env("OLO_DISKBACKUP_HOST_DIR", data_dir)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", data_dir.join("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ctl");
    let line = serde_json::to_string(ask).unwrap();
    child.stdin.as_mut().unwrap().write_all(format!("{line}\n").as_bytes()).unwrap();
    child.wait_with_output().expect("wait ctl")
}

fn ctl(data_dir: &Path, home: &Path, ask: &Ask) -> Value {
    let out = run_ctl(data_dir, home, ask);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "ctl failed for {ask:?}: stdout={stdout} stderr={stderr}");
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("bad json from ctl ({e}): {stdout}"))
}

fn scratch() -> tempfile::TempDir {
    // The host binds a temporary socket with its PID before publishing it.
    test_dir::with_limit("db-", 107 - "/data/diskbackup-host.sock.4294967295".len())
}

fn start_host(data: &Path, home: &Path) -> ChildGuard {
    let serve = ChildGuard(
        Command::new(bin())
            .arg("serve")
            .env("OLO_DISKBACKUP_HOST_DIR", data)
            .env("HOME", home)
            .env("XDG_CACHE_HOME", data.join("cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn serve"),
    );

    let deadline = Instant::now() + HANG_GUARD;
    while !data.join("diskbackup-host.sock").exists() {
        assert!(Instant::now() < deadline, "timed out waiting for diskbackup-host.sock");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::metadata(data.join("diskbackup-host.sock")).unwrap().permissions().mode() & 0o777, 0o600);
    serve
}

#[test]
fn ctl_fails_if_the_host_exits_partway_through_a_reply() {
    let tmp = scratch();
    let listener = UnixListener::bind(tmp.path().join("diskbackup-host.sock")).unwrap();
    let host = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(&client).read_line(&mut request).unwrap();
        assert!(matches!(serde_json::from_str(&request), Ok(Ask::Upgrade)));
        client.write_all(br#"{"upgrading":true"#).unwrap();
    });
    let out = run_ctl(tmp.path(), tmp.path(), &Ask::Upgrade);
    host.join().unwrap();
    assert!(!out.status.success(), "ctl accepted a partial reply");
    assert!(out.stdout.is_empty(), "ctl printed a partial reply");
}

#[test]
fn stop_service_answers_before_the_host_exits() {
    let tmp = scratch();
    let data = tmp.path().join("data");
    let serve = start_host(&data, tmp.path());
    assert_eq!(ctl(&data, tmp.path(), &Ask::StopService)["stopped"], true);
    serve.expect_clean_exit();
}

#[test]
fn stop_service_exits_even_if_the_client_never_reads() {
    let tmp = scratch();
    let data = tmp.path().join("data");
    let serve = start_host(&data, tmp.path());
    let mut client = UnixStream::connect(data.join("diskbackup-host.sock")).unwrap();
    writeln!(client, "{}", serde_json::to_string(&Ask::StopService).unwrap()).unwrap();
    serve.expect_clean_exit();
    drop(client);
}

#[test]
fn host_service_backs_up_watches_lists_and_restores_end_to_end() {
    let tmp = scratch();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(home.join("docs")).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(home.join("docs/hello.txt"), b"hello direct host backup\n").unwrap();
    fs::write(home.join("keep.txt"), b"root file contents").unwrap();

    // 1. --version reports protocol version.
    let ver = Command::new(bin()).arg("--version").output().expect("run --version");
    assert!(ver.status.success());
    assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), format!("olo-diskbackup-host {VERSION}"));

    // 2. Start `serve` with isolated data dir + fake HOME.
    let serve = start_host(&data, &home);

    // 3. Start `watch` stream and confirm initial View arrives immediately.
    let mut watch_child = ChildGuard(
        Command::new(bin())
            .arg("watch")
            .env("OLO_DISKBACKUP_HOST_DIR", &data)
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", data.join("cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn watch"),
    );
    let mut watch_lines = BufReader::new(watch_child.0.stdout.take().unwrap()).lines();
    let first: View = serde_json::from_str(&watch_lines.next().unwrap().unwrap()).expect("initial watch view");
    assert_eq!(first.version, VERSION);
    assert_eq!(first.home, home.display().to_string());

    // 4. Configure Folder target with a generated encryption key over ctl stdin.
    let key_hex = Key::generate().to_hex();
    let set = ctl(&data, &home, &Ask::SetFolder { path: repo_dir.display().to_string(), key_hex: key_hex.clone(), key_in_passwords: true });
    assert_eq!(set["ok"], true, "{set}");
    assert_eq!(fs::metadata(data.join("credentials.json")).unwrap().permissions().mode() & 0o777, 0o600);

    // ExportKey returns the exact configured key.
    let exported = ctl(&data, &home, &Ask::ExportKey);
    assert_eq!(exported["key_hex"].as_str(), Some(key_hex.as_str()));

    // 5. Trigger BackUpNow and read live watch updates until snapshot completes.
    let now_reply = ctl(&data, &home, &Ask::BackUpNow);
    assert_eq!(now_reply["ok"], true);

    let done_view = {
        let mut found = None;
        let wait_until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < wait_until {
            let line = watch_lines.next().expect("watch stream stayed open").expect("read watch line");
            let v: View = serde_json::from_str(&line).expect("parse watch view");
            if v.state.last_ok.is_some() && !v.snapshots.is_empty() {
                found = Some(v);
                break;
            }
        }
        found.expect("backup completed and streamed snapshot over watch")
    };
    let snap_id = done_view.snapshots[0].id.clone();

    // 6. Status probe reflects active backup & snapshot count.
    let st_val = ctl(&data, &home, &Ask::Status);
    let st: ProbeStatus = serde_json::from_value(st_val).expect("parse ProbeStatus");
    assert!(st.enabled && st.snapshots >= 1 && st.last_ok.is_some());

    // 7. ListDir lists backed-up files in ~/docs.
    let listed = ctl(&data, &home, &Ask::ListDir { snapshot: snap_id.clone(), path: home.join("docs").display().to_string() });
    let entries: Vec<RestoreEntry> = serde_json::from_value(listed["entries"].clone()).expect("parse entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "hello.txt");

    // 8. Restore the original and a second copy in the folder the host checked.
    let orig = home.join("docs/hello.txt");
    fs::remove_file(&orig).unwrap();
    let alt = orig.with_file_name("restored_hello.txt");
    let check = ctl(&data, &home, &Ask::CheckExists { paths: vec![orig.display().to_string(), home.join("keep.txt").display().to_string()], check_parent: true });
    let parent = serde_json::from_value(check["parent"].clone()).expect("the checked restore folder");
    let existing: Vec<String> = serde_json::from_value(check["existing"].clone()).unwrap();
    assert_eq!(existing, vec![home.join("keep.txt").display().to_string()]);

    let rest = ctl(
        &data,
        &home,
        &Ask::Restore { snapshot: snap_id, parent: Some(parent), pairs: vec![(orig.display().to_string(), orig.display().to_string()), (orig.display().to_string(), alt.display().to_string())] },
    );
    assert_eq!(rest["ok"], true);

    // Wait for watch stream to report restore completion.
    let wait_until = Instant::now() + Duration::from_secs(15);
    let mut restored_ok = false;
    while Instant::now() < wait_until {
        let line = watch_lines.next().expect("watch open during restore").expect("read watch line");
        let v: View = serde_json::from_str(&line).expect("parse view");
        if let Some(rp) = v.restore
            && !rp.active
            && let Some(res) = rp.result
        {
            assert!(res.is_ok(), "restore failed: {res:?}");
            restored_ok = true;
            break;
        }
    }
    assert!(restored_ok, "restore completed over watch");
    assert_eq!(fs::read(&orig).unwrap(), b"hello direct host backup\n");
    assert_eq!(fs::read(&alt).unwrap(), b"hello direct host backup\n");

    // 9. Ask::Upgrade shuts down the daemon cleanly.
    let up = ctl(&data, &home, &Ask::Upgrade);
    assert_eq!(up["upgrading"], true);
    serve.expect_clean_exit();
}
