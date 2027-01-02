//! Exercise the window commands without a desktop or an existing profile.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

fn host(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_otalk"));
    cmd.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("TMPDIR", home)
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .env("OLO_REX_AGENTS_DIR", home.join("none"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = host(home);
    cmd.arg("--profile").arg(home.join("profile")).args(args);
    cmd
}

/// A desktop where OTalk is on. Every launch may go ahead.
fn desktop(home: &Path) -> PathBuf {
    let path = home.join("desktop.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for launch in listener.incoming().flatten() {
            std::thread::spawn(move || {
                for _ in BufReader::new(&launch).lines().map_while(Result::ok) {
                    let _ = writeln!(&launch, "{}", json!({"type":"ok"}));
                }
            });
        }
    });
    path
}

/// A stand-in for the Rex app that runs on this desktop. It passes on the
/// first launch it is handed.
fn running_rex(home: &Path) -> mpsc::Receiver<Value> {
    // (It listens under the name of its launcher, which this tells.)
    let launcher = host(home).arg("--profile").arg(home.join(".local/share/olo/otalk")).args(["unregister", "rex"]).output().unwrap();
    let launcher: Value = serde_json::from_slice(&launcher.stdout).unwrap();
    let listener = UnixListener::bind(home.join(format!("{}-wayland-0.sock", launcher["desktop"].as_str().unwrap()))).unwrap();
    let (taken, launches) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut launch = String::new();
        BufReader::new(&socket).read_line(&mut launch).unwrap();
        write!(socket, "olo-instance 2\nok\n").unwrap();
        let _ = taken.send(serde_json::from_str(&launch).unwrap());
    });
    launches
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
        &["bundled", "rex", "rex://show"],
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

/// The desktop's other programs ask for a place in Rex whether or not
/// anyone has opened the app before.
#[test]
fn the_first_opening_of_rex_installs_it_and_keeps_the_place() {
    let pane = "rex://show?host=id%3Alocal&session=session%3A7&block=block%3A9";
    for place in [pane, "rex://settings", "/"] {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let home = root.path();
        let launches = running_rex(home);
        let mut child = host(home).args(["bundled", "rex", place]).env("OLO_SOCKET", desktop(home)).spawn().unwrap();
        let launch = launches.recv_timeout(Duration::from_secs(60));
        if launch.is_err() {
            let _ = child.kill();
        }
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(launch.unwrap_or_else(|_| panic!("{place}: {said}"))["args"], json!([place]));
        assert!(out.status.success(), "{place}: {said}");
        assert!(home.join(".local/share/olo/otalk/rex/active.json").is_file(), "{place}");
    }
}

#[test]
fn rex_is_not_installed_for_a_place_it_would_refuse() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let home = root.path();
    let socket = desktop(home);
    for place in [&["--private"][..], &["--quick-terminal"], &["rex://harbor/etc"], &["rex://show?host="], &["https://example.com/"], &["/var/tmp/no such folder"], &["rex://show", "--safe"]] {
        refusal(host(home).args(["bundled", "rex"]).args(place).env("OLO_SOCKET", &socket).output().unwrap());
        assert!(!home.join(".local/share/olo").exists(), "{place:?}");
    }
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
