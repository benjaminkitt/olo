//! Exercise the window commands without a desktop or an existing profile.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_otalk"));
    cmd.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("TMPDIR", home)
        .arg("--profile")
        .arg(home.join("profile"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn refusal(output: Output) -> String {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let reply: Value = serde_json::from_slice(&output.stderr).unwrap();
    reply["error"].as_str().unwrap().to_owned()
}

#[test]
fn window_commands_require_an_enabled_desktop_before_opening_a_profile() {
    let root = tempfile::tempdir().unwrap();
    let commands: &[&[&str]] = &[
        &["open", "hours"],
        &["open", "hours", "--safe", "--private", "--new-window"],
        &["_requested", "hours"],
        &["demo", "rex"],
        &["bundled", "rex"],
        &["bundled", "billing"],
        &["open", "rex", "--quick-terminal"],
        &["rex", "inventory"],
        &["rex", "perform"],
        &["demo", "calculator"],
        &["demo", "atlas", "hours"],
        &["demo", "atlas", "inspector"],
        &["provider-demo", "planner"],
        &["new-app"],
        &["open-package"],
        &["inspector"],
        &["compare", "hours", "edit"],
        &["preview-selected", "hours", "edit", "fields"],
        &["review", "hours", "1", "once"],
        &["review-mapping", "hours", "edit"],
        &["_permission"],
    ];
    for args in commands {
        let error = refusal(command(root.path(), args).output().unwrap());
        assert!(error.contains("Preferences ▸ Experimental"), "{args:?}: {error}");
        assert!(!root.path().join("profile").exists(), "{args:?}");
        assert!(!root.path().join(".local/share/olo").exists(), "{args:?}");
    }
    use std::os::unix::ffi::OsStrExt;
    let raw = root.path().join(std::ffi::OsStr::from_bytes(b"sketch\xff.svg"));
    let error = refusal(command(root.path(), &["open", "draw", "--file"]).arg(raw).output().unwrap());
    assert!(error.contains("Preferences ▸ Experimental"), "{error}");
    assert!(!root.path().join("profile").exists());
}

#[test]
fn restart_markers_do_not_enable_otalk_or_consume_an_unfinished_form() {
    let root = tempfile::tempdir().unwrap();
    let saved = root.path().join("restore.json");
    let form = json!({"form":{"name":"Tides","text":"Show the next tide"},"request":null,"installed":null,"partial":null}).to_string();
    std::fs::write(&saved, &form).unwrap();
    let mut app = command(root.path(), &["new-app"]);
    app.env("OLO_RESTARTED", "1");
    assert!(refusal(app.output().unwrap()).contains("Preferences ▸ Experimental"));
    app.env("OLO_RESTORE", &saved);
    assert!(refusal(app.output().unwrap()).contains("Preferences ▸ Experimental"));
    assert_eq!(std::fs::read_to_string(saved).unwrap(), form);
    assert!(!root.path().join("profile").exists());
}

#[test]
fn only_an_explicit_opt_in_reaches_the_provider_demo() {
    for answer in [json!({"type":"settings","settings":{}}), json!({"type":"error","message":"OTalk is off."}), json!({"type":"ok"})] {
        // Keep the Unix socket path short even under a long build directory.
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let socket = root.path().join("settings.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(listener.accept()).unwrap());
        // An unknown provider stops before the kit opens a window.
        let child = command(root.path(), &["provider-demo", "unknown"]).env("OLO_SOCKET", &socket).spawn().unwrap();
        let (mut stream, _) = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), json!({"type":"begin_otalk_launch"}));
        writeln!(stream, "{answer}").unwrap();
        let error = refusal(child.wait_with_output().unwrap());
        if answer["type"] == "ok" {
            assert_eq!(error, "Choose planner or availability.");
        } else {
            assert!(error.contains("Preferences ▸ Experimental"));
        }
    }
}

#[test]
fn otalk_stopped_during_a_reload_cannot_reopen_after_a_slow_launch() {
    refused_after_reload(&["open", "hours"], "launch-hours");
}

#[test]
fn the_inspector_rechecks_otalk_after_the_profile_startup_lock() {
    refused_after_reload(&["inspector"], "startup");
}

fn refused_after_reload(args: &[&str], lock: &str) {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let init = command(root.path(), &["init", "atlas"]).output().unwrap();
    assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
    let profile = root.path().join("profile");
    std::fs::create_dir_all(profile.join(".run")).unwrap();
    let gate = std::fs::File::create(profile.join(".run").join(lock)).unwrap();
    gate.lock().unwrap();

    let socket = root.path().join("settings.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), json!({"type":"begin_otalk_launch"}));
            tx.send(stream).unwrap();
        }
    });
    let child = command(root.path(), args).env("OLO_SOCKET", &socket).spawn().unwrap();
    let mut initial = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    writeln!(initial, "{}", json!({"type":"ok"})).unwrap();
    drop(initial);
    drop(gate);
    let mut replacement = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    writeln!(replacement, "{}", json!({"type":"error","message":"OTalk is off."})).unwrap();
    assert!(refusal(child.wait_with_output().unwrap()).contains("Preferences ▸ Experimental"));
    assert!(!profile.join("hours/starting.json").exists());
}
