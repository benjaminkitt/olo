//! Token Manager as a separate sign-in's launcher (`olo-pool-sign-in DIR`,
//! what Terminal runs: `olo_token_pool::signin::run`): the built program,
//! started by that name, runs what the pool prepared in the sign-in's
//! directory with its environment set natively (no `/usr/bin/env`, nothing
//! of it in the argv Terminal is given), says who it is there, and becomes
//! the client (executed in its place: a request to end reaches the client
//! whenever it comes); one that can't begin says why, there too. The client
//! is a stand-in shell; nothing here reaches the session (no display, no
//! bus), and nothing is slept on: what's waited for is waited on.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    collections::HashMap,
    os::unix::{fs::DirBuilderExt as _, process::ExitStatusExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// A sign-in's directory, prepared as the pool prepares one for `spec`:
/// private, its launcher a link to the built program.
fn prepared(name: &str, spec: serde_json::Value) -> (tempfile::TempDir, PathBuf) {
    let root = test_dir::new("launch-");
    let dir = root.path().join(format!("olo-pool-signin-{name}"));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    std::fs::DirBuilder::new().mode(0o700).create(dir.join("bin")).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_olo-pool"), dir.join("bin/olo-pool-sign-in")).unwrap();
    std::fs::write(dir.join("launch.json"), spec.to_string()).unwrap();
    (root, dir)
}

/// The launcher as Terminal starts it: by that name, given the directory,
/// in the person's environment (here, a made-up one).
fn launcher(dir: &Path) -> Command {
    let mut c = Command::new(dir.join("bin/olo-pool-sign-in"));
    c.arg(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/home/sam")
        .env("HTTPS_PROXY", "http://127.0.0.1:17892")
        .env("HTTP_PROXY", "http://sam:secret@proxy.corp.example:3128")
        .env("GEMINI_API_KEY", "not-a-key");
    c
}

#[test]
fn the_launcher_sets_the_clients_environment_and_follows_it() {
    let person = serde_json::json!([
        ["PATH", "/usr/bin:/bin"],
        ["HOME", "/home/sam"],
        ["XDG_CONFIG_HOME", null],
        ["XDG_DATA_HOME", null],
        ["XDG_CACHE_HOME", null],
        ["XDG_STATE_HOME", null],
        ["DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"],
        ["BROWSER", null]
    ]);
    let spec = serde_json::json!({"provider": "claude", "program": "/bin/sh", "args": ["-c", "env -0 > \"$CLAUDE_CONFIG_DIR/env\"; exit 3"], "pools": ["http://127.0.0.1:17892"], "person": person});
    let (_s, dir) = prepared("env", spec);
    let status = launcher(&dir).status().unwrap();
    assert_eq!(status.code(), Some(3), "the client's exit isn't the launcher's");
    let env: HashMap<String, String> =
        std::fs::read(dir.join("env")).unwrap().split(|b| *b == 0).filter_map(|kv| std::str::from_utf8(kv).ok()?.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned()))).collect();
    let d = dir.display().to_string();
    assert_eq!(env["HOME"], "/home/sam", "the person's own home");
    assert_eq!(env["CLAUDE_CONFIG_DIR"], d, "its sign-in's folder");
    assert_eq!(env["PATH"], "/usr/bin:/bin");
    // (The person's own environment as the launcher was given it: Claude
    // Code's sign-in is pointed at the pool by its settings, not by
    // anything here.)
    assert_eq!(env["HTTPS_PROXY"], "http://127.0.0.1:17892");
    assert_eq!(env["HTTP_PROXY"], "http://sam:secret@proxy.corp.example:3128");
    // It said who it was, for the pool to follow.
    let said = std::fs::read_to_string(dir.join(".launched")).unwrap();
    assert_eq!(said.split_whitespace().count(), 2, "{said}");
}

struct Client(Child);

impl Drop for Client {
    fn drop(&mut self) {
        // The test can fail before the client says it is ready.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// It becomes its client: asked to end (the pool's Cancel) while the
/// client runs, the client ends, nothing left between to pass it on (or
/// to be asked first, and leave the client running: Astra's review,
/// 2026-11-28, #13; Neon's, #4); one whose client can't begin says why,
/// in Terminal and for the pool; a directory that isn't a sign-in the pool
/// began runs nothing.
#[test]
fn the_launcher_becomes_its_client_and_runs_only_a_prepared_sign_in() {
    use std::io::Read as _;
    // Only the client writes the marker. It then waits on our input so
    // it is still there when Cancel sends SIGTERM, even on a busy host.
    let spec = serde_json::json!({"provider": "claude", "program": "/bin/sh", "args": ["-c", "printf +; read -r line"], "pools": []});
    let (_s, dir) = prepared("end", spec);
    let mut running = Client(launcher(&dir).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
    let pid = running.0.id();
    let deadline = Instant::now() + Duration::from_secs(75);
    let mut out = running.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut marker = [0];
        let _ = tx.send(out.read_exact(&mut marker).map(|()| marker));
    });
    let up = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the client never said it was up").unwrap();
    assert_eq!(up, *b"+");
    let said = std::fs::read_to_string(dir.join(".launched")).unwrap();
    assert_eq!(said.split_whitespace().next(), Some(pid.to_string().as_str()), "the pid it said isn't its client's");
    // SAFETY: this is our own child and has not been reaped.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    assert_eq!(test_child::wait(&mut running.0, deadline).signal(), Some(libc::SIGTERM), "its client wasn't what was asked to end");
    // Its client can't begin: why, in Terminal and in its directory.
    let spec = serde_json::json!({"provider": "claude", "program": "/nonexistent/claude", "args": [], "pools": []});
    let (_n, dir) = prepared("never", spec);
    let out = launcher(&dir).output().unwrap();
    assert_eq!(out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Couldn’t start /nonexistent/claude"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(std::fs::read_to_string(dir.join(".ended")).unwrap().starts_with("Couldn’t start /nonexistent/claude"));
    // Not prepared (no spec): nothing run, said in Terminal.
    std::fs::remove_file(dir.join("launch.json")).unwrap();
    std::fs::remove_file(dir.join(".ended")).unwrap();
    let out = launcher(&dir).output().unwrap();
    assert_eq!(out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&out.stderr).contains("isn’t a sign-in Token Manager began"), "{}", String::from_utf8_lossy(&out.stderr));
}
