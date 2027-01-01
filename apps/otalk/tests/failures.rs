//! Run the installed command paths in a disposable home without a desktop.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Home(TempDir);

impl Home {
    fn new() -> Result<Self> {
        // Also keep control socket names under the Unix path length limit.
        let home = Self(tempfile::Builder::new().prefix("otalk-failure-").tempdir_in("/var/tmp")?);
        Ok(home)
    }

    fn run_dir(&self) -> Result<PathBuf> {
        let root = self.0.path().join("p");
        let dir = root.join(".run");
        fs::create_dir_all(&dir)?;
        for path in [&root, &dir] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        Ok(dir)
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.0.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_otalk"));
        cmd.current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_RUNTIME_DIR", root)
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REX_AGENTS_DIR", root.join("unused"))
            .arg("--profile")
            .arg(root.join("p"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn success(&self, args: &[&str]) -> Result<Value> {
        let out = self.command(args).output()?;
        assert!(out.status.success(), "{args:?} failed. {}", String::from_utf8_lossy(&out.stderr));
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}

fn failure(out: Output) -> Result<String> {
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let reply: Value = serde_json::from_slice(&out.stderr)?;
    assert_eq!(reply["ok"], false);
    let message = reply["error"].as_str().unwrap();
    assert!(!message.is_empty());
    Ok(message.to_owned())
}

#[test]
fn closing_a_preview_keeps_its_files_until_the_screen_is_known_to_have_stopped() -> Result<()> {
    let home = Home::new()?;
    home.run_dir()?;
    let name = "otalk-check";
    let close = ["stop-preview", name];
    let folder = home.0.path().join("p/.previews").join(name);
    fs::create_dir_all(&folder)?;
    let identity = folder.join("screen.json");
    let snapshot = folder.join("before.json");
    // The saved PID belongs to this test now, so the session is gone.
    let launch = serde_json::to_vec(&json!({"pid":std::process::id(),"started":1,"token":null}))?;
    fs::write(&identity, &launch)?;
    fs::write(&snapshot, b"example")?;
    let screens = olo_xdg::screens_runtime_dir(home.0.path());
    fs::create_dir_all(&screens)?;
    let descriptor = screens.join(format!("{name}.json"));
    fs::write(&descriptor, b"broken")?;
    failure(home.command(&close).output()?)?;
    assert_eq!(fs::read(&identity)?, launch);
    assert_eq!(fs::read(&snapshot)?, b"example");
    fs::remove_file(descriptor)?;
    assert_eq!(home.success(&close)?["stopped"], name);
    assert!(!folder.exists());
    Ok(())
}

#[test]
fn corrupt_layer_allows_safe_start_and_offline_repair() -> Result<()> {
    let home = Home::new()?;
    home.success(&["init", "atlas"])?;
    home.success(&["samples", "apps"])?;
    let add = ["layer", "hours", "add", "apps/layers/weekly-totals.otalk"];
    let revision = home.success(&["status", "hours"])?;
    let staged = home.0.path().join("apps/layers/weekly-totals.otalk");
    let original = fs::read(&staged)?;
    fs::write(&staged, b"unfinished private layer\xff")?;
    let message = failure(home.command(&add).output()?)?;
    assert!(!message.contains("unfinished private layer"));
    assert_eq!(home.success(&["status", "hours"])?, revision);
    fs::write(staged, original)?;
    let receipt = home.success(&add)?;
    let key = receipt["layer_sha256"]["weekly-totals"].as_str().unwrap();
    let layer = home.0.path().join("p/hours/objects").join(key);
    let original = fs::read(&layer)?;
    let private = "Diary text that must never appear in a diagnostic";
    fs::write(&layer, private)?;
    for _ in 0..2 {
        let message = failure(home.command(&["probe", "hours"]).output()?)?;
        assert!(!message.contains(private) && !message.contains("Pier plan"));
    }
    let report = home.success(&["diagnose", "hours"])?;
    assert_eq!(report["unfinished"]["count"], 2);
    assert_eq!(report["unfinished"]["revision"], receipt["revision"]);
    assert_eq!(report["package"]["revision"], receipt["revision"]);
    assert_eq!(report["package"]["layers"], json!(["weekly-totals"]));
    assert_eq!(report["active_compiles"], false);
    assert_eq!(report["base_compiles"], true);
    assert!(!report.to_string().contains(private));
    assert_eq!(home.success(&["probe", "hours", "--safe"])?["safe"], true);
    assert_eq!(home.success(&["diagnose", "hours"])?["unfinished"], report["unfinished"]);
    assert_eq!(home.success(&["export", "hours", "base.otpack"])?["id"], "hours");
    assert!(home.success(&["probe", "notebook"])?["controls"].as_u64().unwrap() > 0);
    fs::write(layer, original)?;
    assert_eq!(home.success(&["probe", "hours"])?["safe"], false);
    assert!(home.success(&["diagnose", "hours"])?["unfinished"].is_null());
    assert_eq!(home.success(&["status", "hours"])?["revision"], receipt["revision"]);
    Ok(())
}

#[test]
fn a_short_write_leaves_no_partial_export() -> Result<()> {
    let home = Home::new()?;
    home.success(&["init", "blank"])?;
    let before = home.success(&["status", "hours"])?;
    let mut export = home.command(&["export", "hours", "hours.otpack"]);
    // SAFETY: these calls change only the child after fork. Ignoring
    // SIGXFSZ makes the short write return EFBIG to the command.
    unsafe {
        export.pre_exec(|| {
            let limit = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
            if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let message = failure(export.output()?)?;
    assert!(message.contains(&format!("os error {}", libc::EFBIG)), "{message}");
    assert!(!home.0.path().join("hours.otpack").try_exists()?);
    assert_eq!(home.success(&["status", "hours"])?, before);
    let written = home.success(&["export", "hours", "hours.otpack"])?;
    assert_eq!(home.success(&["inspect", "hours.otpack"])?["inspection"]["sha256"], written["sha256"]);
    Ok(())
}

const PROTOCOL: u32 = 1;
const WAIT: Duration = Duration::from_secs(8);

fn read_packet(socket: &mut UnixStream) -> Result<Value> {
    socket.set_read_timeout(Some(WAIT))?;
    let mut word = [0; 4];
    socket.read_exact(&mut word)?;
    assert_eq!(u32::from_be_bytes(word), PROTOCOL);
    socket.read_exact(&mut word)?;
    let n = u32::from_be_bytes(word) as usize;
    assert!((1..=1024 * 1024).contains(&n));
    let mut body = vec![0; n];
    socket.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn write_packet(socket: &mut UnixStream, body: Value) -> Result<()> {
    let bytes = serde_json::to_vec(&body)?;
    socket.write_all(&PROTOCOL.to_be_bytes())?;
    socket.write_all(&(bytes.len() as u32).to_be_bytes())?;
    socket.write_all(&bytes)?;
    Ok(())
}

#[test]
fn a_failed_vote_and_unwritable_receipt_cannot_report_success() -> Result<()> {
    let home = Home::new()?;
    home.success(&["init", "atlas"])?;
    home.success(&["probe", "hours"])?;
    home.success(&["samples", "apps"])?;
    let original = home.success(&["status", "hours"])?;
    let app = home.0.path().join("p/hours");
    let key = blake3::hash(b"hours");
    let listener = UnixListener::bind(home.run_dir()?.join(format!("normal-{}", &key.to_hex()[..24])))?;
    let child = home.command(&["layer", "hours", "add", "apps/layers/weekly-totals.otalk"]).spawn()?;
    let mut pending = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: poll writes one entry for the live listener.
    assert_eq!(unsafe { libc::poll(&mut pending, 1, WAIT.as_millis() as i32) }, 1);
    let (mut socket, _) = listener.accept()?;
    let proposal = read_packet(&mut socket)?;
    assert_eq!(proposal["id"], "hours");
    for _ in 0..2 {
        write_packet(&mut socket, json!({"Ok":null}))?;
        assert_eq!(read_packet(&mut socket)?, json!({"Ok":null}));
    }
    let receipt = app.join("active.json");
    let after: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
    assert_eq!(after["revision"], proposal["revision"]);
    fs::set_permissions(&app, fs::Permissions::from_mode(0o500))?;
    write_packet(&mut socket, json!({"Err":"The staged window failed."}))?;
    let release = read_packet(&mut socket)?;
    let result = child.wait_with_output()?;
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700))?;
    assert!(release["Err"].is_string());
    let problem = failure(result)?;
    let installed: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
    if installed["revision"] == proposal["revision"] {
        assert!(problem.contains("recover"), "{problem}");
        assert_eq!(fs::read_to_string(app.join("voting"))?, proposal["revision"]);
    }
    drop((socket, listener));
    home.success(&["probe", "hours"])?;
    assert_eq!(home.success(&["status", "hours"])?["revision"], original["revision"]);
    assert!(!app.join("voting").exists());
    Ok(())
}

#[test]
fn incompatible_clients_cannot_start_work_or_stop_the_owner() -> Result<()> {
    let home = Home::new()?;
    let run = home.run_dir()?;
    let lease = File::create(run.join("lease"))?;
    lease.lock_shared()?;
    let (mut ready, writer) = UnixStream::pair()?;
    let mut owner = home.command(&["_owner"]).stdout(Stdio::from(OwnedFd::from(writer))).spawn()?;
    assert_eq!(read_packet(&mut ready)?["Ok"]["protocol"], PROTOCOL);
    for version in [PROTOCOL - 1, PROTOCOL + 1] {
        let mut socket = UnixStream::connect(run.join("control"))?;
        socket.write_all(&version.to_be_bytes())?;
        assert!(read_packet(&mut socket)?["Err"].as_str().unwrap().contains("Incompatible"));
    }
    let mut socket = UnixStream::connect(run.join("control"))?;
    write_packet(&mut socket, json!("Hello"))?;
    assert_eq!(read_packet(&mut socket)?["Ok"]["protocol"], PROTOCOL);
    drop(lease);
    assert!(owner.wait()?.success());
    Ok(())
}

#[test]
fn an_interrupted_or_incompatible_owner_never_receives_an_operation() -> Result<()> {
    let home = Home::new()?;
    let path = home.run_dir()?.join("control");
    let key = blake3::hash(home.0.path().join("p").canonicalize()?.as_os_str().as_encoded_bytes());
    let listener = UnixListener::bind(&path)?;
    for version in [None, Some(PROTOCOL - 1), Some(PROTOCOL + 1)] {
        let child = home.command(&["records"]).spawn()?;
        let mut pending = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: the live listener owns the fd. Poll writes one entry.
        assert_eq!(unsafe { libc::poll(&mut pending, 1, WAIT.as_millis() as i32) }, 1);
        let (mut socket, _) = listener.accept()?;
        assert_eq!(read_packet(&mut socket)?, "Hello");
        if let Some(v) = version {
            write_packet(&mut socket, json!({"Ok":{"profile": &key.to_hex()[..24], "protocol":v}}))?;
        }
        drop(socket);
        let message = failure(child.wait_with_output()?)?;
        if version.is_some() {
            assert!(message.to_lowercase().contains("incompatible"), "{message}");
        }
        listener.set_nonblocking(true)?;
        assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }
    drop(listener);
    fs::remove_file(&path)?;
    assert!(home.success(&["records"])?.is_array());
    Ok(())
}
