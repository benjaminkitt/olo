//! The user's installation, server and shell all run inside one private
//! namespace. Only the saved release response and archive stand in for
//! HTTPS. No administrator command reaches a service manager.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use olo_rex_client::{
    ClientIdentity, ControlClient, DATA_TERMINAL_SUBPROTOCOL, ServerStatus, TerminalDataStream, TerminalStreamFrame,
    manage::{
        self,
        upgrade::{self, Activation, Channel, Installation, Runtime},
    },
    provision::{Failed, Ran, Runner},
    tune::RexScope,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::AtomicBool,
    time::Duration,
};
use tokio::{
    net::UnixStream,
    process::{Child, Command},
    time::{sleep, timeout},
};

#[path = "managed_idle/accounts.rs"]
mod accounts;

#[path = "managed_idle/program.rs"]
mod program;

#[path = "managed_idle/startup.rs"]
mod startup;

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const NAME: &str = "verified_personal_upgrade_activates_after_idle";
const TARBALL: &str = "verified_system_tarball_replacement_and_return";
const HOME: &str = "/work/home";
const BIN: &str = "/work/home/.local/bin";
const PROGRAM: &str = "/work/home/.local/bin/rex";
const SOCKET: &str = "/work/run/rex.sock";
const CONFIG: &str = "/work/home/.config/rex/init.lua";
const TARGET: &str = "1.1.0-snapshot.3930";
const COMMIT: &str = "bd39af3f1a26671e1a3581c77360bbeca6900d0e";
const TARGET_SHA: &str = "b5c49f63f61e221d7d14a42249986a3ac5259edabd29bfd241099bae8c6ebc45";
const PREVIOUS: [(&str, u32, &str); 3] = [
    ("1.0.1", 31, "5edbd023e837b88cc376b547ac0c8408091930ba61cb941e5b429da1e22a19ac"),
    ("1.1.0-preview.4", 69, "72d7f048dcc5c49496a45f9fd1399664519442bbaf989ec31283f5bc3dd54eb6"),
    ("1.1.0-snapshot.3927", 75, "d26a3b2ea91bdd6189aad22dcc2946e556df8fd0df7300eb44dccec60bdaf3d2"),
];

fn digest(file: impl AsRef<Path>) -> Result<String> {
    let mut file = fs::File::open(file)?;
    let mut hash = Sha256::new();
    let mut part = vec![0; 65536];
    loop {
        let n = file.read(&mut part)?;
        if n == 0 {
            break;
        }
        hash.update(&part[..n]);
    }
    Ok(hash.finalize().iter().map(|v| format!("{v:02x}")).collect())
}

fn isolated(dir: &Path, uid: u32, gid: u32, user: &str) -> Result<std::process::Command> {
    assert_ne!(unsafe { libc::geteuid() }, 0, "this fixture runs as a regular user");
    for name in ["etc", "home", "run", "state", "tmp", "tools", "empty"] {
        let path = dir.join(name);
        fs::create_dir(&path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    fs::write(dir.join("etc/passwd"), format!("{user}:x:{uid}:{gid}:Fixture:{HOME}:/bin/sh\n"))?;
    fs::write(dir.join("etc/group"), format!("{user}:x:{gid}:\n"))?;
    fs::write(dir.join("etc/nsswitch.conf"), "passwd: files\ngroup: files\nhosts: files\n")?;
    fs::write(dir.join("etc/os-release"), "ID=fedora\n")?;
    let mut run = std::process::Command::new("/usr/bin/bwrap");
    run.env_clear()
        .args([
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/usr/lib",
            "/usr/lib",
            "--ro-bind-try",
            "/usr/lib64",
            "/usr/lib64",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--symlink",
            "usr/bin",
            "/bin",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--dir",
            "/run/user",
            "--bind",
        ])
        .arg(dir)
        .arg("/work")
        .arg("--ro-bind")
        .arg(dir.join("etc"))
        .arg("/etc")
        .arg("--bind")
        .arg(dir.join("run"))
        .arg(format!("/run/user/{uid}"))
        .arg("--bind")
        .arg(dir.join("tmp"))
        .arg("/tmp")
        .arg("--bind")
        .arg(dir.join("tmp"))
        .arg("/var/tmp");
    Ok(run)
}

fn outer(pins: &Path, previous: &str, test: &str) -> Result {
    let scratch = test_dir::new("rex-update-");
    let dir = scratch.path();
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let mut run = isolated(dir, uid, gid, "fixture")?;
    let archive = |v: &str| pins.join(v).join("rex-linux-amd64.tar.gz");
    run.arg("--ro-bind")
        .arg(env::current_exe()?)
        .arg("/suite")
        .arg("--ro-bind")
        .arg(archive(previous))
        .arg("/before.tar.gz")
        .arg("--ro-bind")
        .arg(archive(TARGET))
        .arg("/after.tar.gz")
        .arg("--ro-bind")
        .arg(pins.join("snapshot.json"))
        .arg("/snapshot.json");
    if test == TARBALL {
        // Only the user namespace maps the caller to root. Both writable
        // destinations are empty directories under this test's private root.
        fs::create_dir(dir.join("bin"))?;
        fs::create_dir(dir.join("backup"))?;
        fs::create_dir(dir.join("etc/rex"))?;
        fs::write(dir.join("etc/rex/init.lua"), "-- private system settings\n")?;
        fs::write(dir.join("etc/passwd"), "root:x:0:0:Fixture:/work/home:/bin/sh\n")?;
        fs::write(dir.join("etc/group"), "root:x:0:\n")?;
        run.args(["--uid", "0", "--gid", "0", "--bind"])
            .arg(dir.join("bin"))
            .arg("/usr/local/bin")
            .arg("--bind")
            .arg(dir.join("backup"))
            .arg("/var/backups/olo-rex")
            .arg("--ro-bind")
            .arg(pins.join("stable.json"))
            .arg("/stable.json");
    }
    // No copy of Rex, package tools, terminal settings or system bus from the host.
    if Path::new("/usr/lib/systemd/system").is_dir() {
        run.arg("--ro-bind").arg(dir.join("empty")).arg("/usr/lib/systemd/system");
    }
    for tool in ["bash", "sh", "uname", "id", "getent", "readlink", "mkdir", "cp", "mktemp", "sha256sum", "cut", "chmod", "tar", "gzip", "wc", "head", "timeout", "tr", "sed", "grep", "rm", "ln", "mv"]
    {
        let path = format!("/usr/bin/{tool}");
        run.args(["--ro-bind", &path, &path]);
    }
    let status = run
        .args([
            "--clearenv",
            "--setenv",
            "HOME",
            HOME,
            "--setenv",
            "SHELL",
            "/bin/sh",
            "--setenv",
            "USER",
            "fixture",
            "--setenv",
            "PATH",
            if test == TARBALL { "/work/tools:/usr/local/bin:/usr/bin:/bin" } else { "/work/tools:/work/home/.local/bin:/usr/bin:/bin" },
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--setenv",
            "XDG_RUNTIME_DIR",
            "/work/run",
            "--setenv",
            "XDG_STATE_HOME",
            "/work/state",
            "--setenv",
            "REX_SERVER_SOCKET",
            SOCKET,
            "--setenv",
            "REX_UPGRADE_FIXTURE",
            previous,
            "--chdir",
            HOME,
            "--",
            "/suite",
            "--ignored",
            "--exact",
            test,
            "--nocapture",
        ])
        .stdin(Stdio::null())
        .status()?;
    assert!(status.success(), "private {previous} upgrade failed: {status}");
    assert!(dir.join("passed").is_file(), "the inner test did not run");
    Ok(())
}

struct Personal {
    writes: usize,
}

impl Runner for Personal {
    fn account(&self) -> Option<&str> {
        Some("fixture")
    }
    fn rex_scope(&self) -> Option<RexScope> {
        Some(RexScope::User)
    }

    async fn run(&mut self, root: bool, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> std::result::Result<Ran, Failed> {
        let answer = |text: String| Ran { status: Some(0), stdout: text.clone(), output: text, ..Default::default() };
        if root {
            // The account has no system installation. Never elevate.
            let text = if command.contains("uname -s") {
                "os=Linux\ndistro=fedora\narchitecture=x86_64\nuser=root\nuid=0\nfetch=curl\n"
            } else {
                assert!(command.contains("ActiveEnterTimestampMonotonic") || command.contains("OLO_REX_MODE=") || command.contains("/etc/rex/accounts"));
                ""
            };
            return Ok(answer(text.into()));
        }
        if command.starts_with("curl ") {
            if command.ends_with("https://blob.superlogical.com/api/releases/rex/snapshot") {
                return Ok(answer(fs::read_to_string("/snapshot.json").unwrap()));
            }
            return Ok(Ran { status: Some(22), ..Default::default() });
        }
        if !command.contains("uname -s") {
            assert!(command.contains(" olo-rex-update --user "), "unexpected account command");
            self.writes += 1;
        }
        let ran = Command::new("/bin/sh").args(["-c", command]).kill_on_drop(true).output().await.unwrap();
        let stdout = String::from_utf8(ran.stdout).unwrap();
        for line in stdout.lines() {
            said(line);
        }
        let stderr = String::from_utf8_lossy(&ran.stderr).into_owned();
        if !ran.status.success() {
            eprintln!("account command {:?}: {stderr}", ran.status.code());
        }
        Ok(Ran { status: ran.status.code().map(|code| code as u32), output: stdout.clone(), stdout, stderr, ..Default::default() })
    }
}

async fn start() -> Result<(Child, ControlClient)> {
    let address = format!("unix://{SOCKET}");
    let child = Command::new(PROGRAM)
        .args(["-S", &address, "server", "run", "--listen", &address, "--restore=false", "--exit-empty", "--state-dir", "/work/state", "--config", CONFIG])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    ready(child, Path::new(SOCKET)).await
}

async fn ready(mut child: Child, address: &Path) -> Result<(Child, ControlClient)> {
    let socket = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(std::io::Error::other(format!("server exited {status}")));
            }
            if let Ok(stream) = UnixStream::connect(address).await {
                return Ok(stream);
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let (control, _events) = ControlClient::connect_unix(socket, ClientIdentity::olo_rex(None)).await?;
    Ok((child, control))
}

async fn observe(control: &ControlClient) -> Result<(ServerStatus, Runtime)> {
    let status = control.server_status().await?.payload;
    let version = control.server_version().await?.payload;
    assert!(status.exit_empty);
    Ok((status, Runtime { version: version.version, commit: version.commit, maximum: version.api_revision, selected: control.api_revision() }))
}

async fn until(stream: &mut TerminalDataStream<UnixStream>, mark: u8) -> Result {
    timeout(Duration::from_secs(8), async {
        loop {
            let TerminalStreamFrame::Bytes(bytes) = stream.next_frame().await? else {
                return Err::<(), _>(olo_rex_client::RexError::Closed("the test shell closed".into()));
            };
            if bytes.contains(&mark) {
                return Ok(());
            }
        }
    })
    .await??;
    Ok(())
}

async fn idle(mut child: Child, ctrl: ControlClient) -> Result {
    assert_eq!(ctrl.server_status().await?.payload.session_count, 0);
    assert!(child.try_wait()?.is_none(), "server left while a client was connected");
    ctrl.close();
    drop(ctrl);
    let ended = timeout(Duration::from_secs(150), child.wait()).await.map_err(|_| "Rex did not exit naturally")??;
    assert!(ended.success(), "idle exit failed: {ended}");
    Ok(())
}

async fn exercise(previous: &str, revision: u32, old_digest: &str) -> Result {
    assert_eq!(digest("/before.tar.gz")?, old_digest);
    assert_eq!(digest("/after.tar.gz")?, TARGET_SHA);
    fs::create_dir_all(BIN)?;
    fs::create_dir_all(Path::new(CONFIG).parent().unwrap())?;
    fs::write(CONFIG, b"-- preserved by the managed upgrade\n")?;
    let config = fs::read(CONFIG)?;
    tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open("/before.tar.gz")?)).unpack(BIN)?;
    let before = digest(PROGRAM)?;
    // The download source is local. The production script still checks
    // the original archive's byte count, checksum, version and commit.
    fs::write(
        "/work/tools/curl",
        r#"#!/bin/sh
set -eu
while [ "$1" != -o ]; do shift; done
[ "$3" = "https://blob.superlogical.com/download/rex/snapshot/bd39af3f1a26671e1a3581c77360bbeca6900d0e/rex-linux-amd64.tar.gz" ]
cp /after.tar.gz "$2"
"#,
    )?;
    fs::set_permissions("/work/tools/curl", fs::Permissions::from_mode(0o700))?;
    let (mut old, ctrl) = start().await?;
    let (identity, running) = observe(&ctrl).await?;
    assert_eq!((running.version.as_str(), running.selected), (previous, revision));
    let session = ctrl.session_create(Some("Keep running"), Some(json!({"command":["/bin/sh"], "cwd": HOME}))).await?.payload;
    let sid = session["session_id"].as_str().ok_or("session ID missing")?;
    let bid = session["initial_windows"][0]["block_ids"][0].as_str().ok_or("block ID missing")?;
    ctrl.session_attach(sid).await?;
    let ticket = ctrl.data_connect(sid, bid, "terminal", DATA_TERMINAL_SUBPROTOCOL).await?.payload.ticket;
    let mut stream = TerminalDataStream::connect_hello(UnixStream::connect(SOCKET).await?, "localhost", &ticket).await?;
    let TerminalStreamFrame::Bytes(snapshot) = timeout(Duration::from_secs(8), stream.next_frame()).await?? else { return Err("no shell snapshot".into()) };
    assert!(snapshot.starts_with(b"GHOSTSNP"));
    ctrl.terminal_write(sid, bid, "saved=alive; printf '\\005'\n").await?;
    until(&mut stream, 5).await?;

    let mut machine = Personal { writes: 0 };
    let state = manage::look(&mut machine, true).await.map_err(|f| f.why)?;
    assert_eq!(state.upgrade.commit, running.commit);
    let plan = state.update_plan(Some(Channel::Snapshot))?;
    assert_eq!(plan.method, Installation::User);
    assert_eq!(plan.candidate.sha256, TARGET_SHA);
    assert_eq!(plan.candidate.commit, COMMIT);
    let mut after = upgrade::apply(&mut machine, &plan, true, &AtomicBool::new(false), &mut |line| eprintln!("{line}")).await.map_err(|f| f.why)?;
    assert_eq!(machine.writes, 1);
    assert_ne!(digest(PROGRAM)?, before);
    let backup = Path::new(HOME).join(after.upgrade.recovery.as_deref().unwrap().strip_prefix("~/").unwrap());
    assert_eq!(digest(backup.join("rex"))?, before);
    assert_eq!(fs::read(backup.join("config/init.lua"))?, config);
    assert_eq!(fs::read(CONFIG)?, config);
    assert!(old.try_wait()?.is_none());
    let (still, runtime) = observe(&ctrl).await?;
    assert_eq!(identity.instance_id, still.instance_id);
    assert_eq!(identity.pid, still.pid);
    assert_eq!(runtime.commit, running.commit);
    after.upgrade.running = Some(runtime);
    assert_eq!(after.upgrade.activation(), Activation::Pending);
    ctrl.terminal_write(sid, bid, "test \"$saved\" = alive && printf '\\006'\n").await?;
    until(&mut stream, 6).await?;
    stream.close_clean().await;
    ctrl.session_destroy(sid).await?;
    idle(old, ctrl).await?;

    let (new, activated) = start().await?;
    let (now, runtime) = observe(&activated).await?;
    assert_ne!(identity.instance_id, now.instance_id);
    assert_eq!(identity.host_id, now.host_id);
    assert_eq!((runtime.version.as_str(), runtime.commit.as_str(), runtime.maximum, runtime.selected), (TARGET, COMMIT, 75, 75));
    after.upgrade.running = Some(runtime);
    assert_eq!(after.upgrade.activation(), Activation::Active);
    assert_eq!(fs::read(CONFIG)?, config);
    idle(new, activated).await?;
    eprintln!("Verified {previous} (API {revision}) to {TARGET} (API 75), pending then active after natural exit");
    fs::write("/work/passed", b"ok")?;
    Ok(())
}

#[test]
#[ignore = "needs OLO_REX_UPGRADE_PINS and a working unprivileged Bubblewrap"]
fn verified_personal_upgrade_activates_after_idle() -> Result {
    if env::current_exe()? == Path::new("/suite") {
        let version = env::var("REX_UPGRADE_FIXTURE")?;
        let &(old, revision, sha) = PREVIOUS.iter().find(|(v, _, _)| *v == version).ok_or("unknown upgrade source")?;
        assert_eq!(env::var("HOME")?, HOME);
        assert_eq!(env::var("REX_SERVER_SOCKET")?, SOCKET);
        assert_ne!(unsafe { libc::geteuid() }, 0);
        return tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(exercise(old, revision, sha));
    }
    let pins = PathBuf::from(env::var_os("OLO_REX_UPGRADE_PINS").ok_or("point OLO_REX_UPGRADE_PINS at the four captured release folders")?).canonicalize()?;
    for (version, _, _) in PREVIOUS {
        outer(&pins, version, NAME)?;
    }
    Ok(())
}

// No package database, service manager or real account exists in this guest.
// Discovery uses the installed program. Only the owner identity, feeds and
// download transport are fixtures.
struct ArchiveMachine {
    writes: usize,
}

impl Runner for ArchiveMachine {
    fn account(&self) -> Option<&str> {
        Some("fixture")
    }
    fn rex_scope(&self) -> Option<RexScope> {
        Some(RexScope::User)
    }

    async fn run(&mut self, root: bool, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> std::result::Result<Ran, Failed> {
        let answer = |text: String| Ran { status: Some(0), stdout: text.clone(), output: text, ..Default::default() };
        if command.starts_with("curl ") {
            assert!(root);
            let file = if command.ends_with("/stable") {
                "/stable.json"
            } else if command.ends_with("/snapshot") {
                "/snapshot.json"
            } else {
                return Ok(Ran { status: Some(22), ..Default::default() });
            };
            return Ok(answer(fs::read_to_string(file).unwrap()));
        }
        if command.contains(" olo-rex-update ") {
            assert!(root && command.contains(" olo-rex-update --tarball "));
            self.writes += 1;
        } else if !command.contains("uname -s") {
            assert!(command.contains("ActiveEnterTimestampMonotonic") || command.contains("OLO_REX_MODE=") || command.contains("/etc/rex/accounts"));
            return Ok(answer(String::new()));
        }
        let mut run = Command::new("/bin/sh");
        run.args(["-c", command]).kill_on_drop(true);
        let ran = timeout(Duration::from_secs(40), run.output()).await.unwrap().unwrap();
        let mut stdout = String::from_utf8(ran.stdout).unwrap();
        if !root {
            assert!(stdout.contains("user=root\nuid=0\n"));
            stdout = stdout.replace("user=root\nuid=0\n", "user=fixture\nuid=1000\n");
        }
        for line in stdout.lines() {
            said(line);
        }
        Ok(Ran { status: ran.status.code().map(|n| n as u32), output: stdout.clone(), stdout, ..Default::default() })
    }
}

async fn archive_replacement() -> Result {
    const SYSTEM: &str = "/usr/local/bin";
    const EXE: &str = "/usr/local/bin/rex";
    const SETTINGS: &str = "/etc/rex/init.lua";
    assert_eq!(digest("/before.tar.gz")?, PREVIOUS[0].2);
    assert_eq!(digest("/after.tar.gz")?, TARGET_SHA);
    let settings = fs::read(SETTINGS)?;
    tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open("/before.tar.gz")?)).unpack(SYSTEM)?;
    let expected = Path::new("/work/expected");
    tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open("/after.tar.gz")?)).unpack(expected)?;
    let original = digest(EXE)?;
    let installed = Path::new(SYSTEM);
    fs::write(installed.join("rex-net-custom"), b"keep")?;
    fs::write(
        "/work/tools/curl",
        r#"#!/bin/sh
set -eu
while [ "$1" != -o ]; do shift; done
case "$3" in
  https://blob.superlogical.com/download/rex/stable/fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0/rex-linux-amd64.tar.gz) cp /before.tar.gz "$2" ;;
  https://blob.superlogical.com/download/rex/snapshot/bd39af3f1a26671e1a3581c77360bbeca6900d0e/rex-linux-amd64.tar.gz) cp /after.tar.gz "$2" ;;
  *) exit 11 ;;
esac
if [ -f /work/damaged ]; then printf damaged >"$2"; fi
"#,
    )?;
    fs::set_permissions("/work/tools/curl", fs::Permissions::from_mode(0o700))?;
    let mut machine = ArchiveMachine { writes: 0 };
    let cancel = AtomicBool::new(false);
    let state = manage::look(&mut machine, true).await.map_err(|e| e.why)?;
    let update = state.update_plan(Some(Channel::Snapshot))?;
    assert_eq!(update.method, Installation::Tarball);
    assert_eq!(update.path, EXE);
    assert_eq!(update.candidate.sha256, TARGET_SHA);
    assert!(upgrade::apply(&mut machine, &update, true, &AtomicBool::new(true), &mut |_| {}).await.is_err());
    assert_eq!(machine.writes, 0);
    fs::write("/work/damaged", b"1")?;
    let failure = upgrade::apply(&mut machine, &update, true, &cancel, &mut |_| {}).await.unwrap_err();
    assert!(failure.why.contains("verifying the download"));
    assert_eq!(machine.writes, 1);
    assert_eq!(digest(EXE)?, original);
    assert_eq!(fs::read(SETTINGS)?, settings);
    assert!(!installed.join("rex-net-pair").exists());
    fs::remove_file("/work/damaged")?;

    // Fail the last rename after both new helpers are visible. One replaced
    // an existing file. The other did not exist in the older installation.
    let tailscale = installed.join("rex-net-tailscale");
    let pair = installed.join("rex-net-pair");
    fs::write(&tailscale, b"original helper")?;
    fs::set_permissions(&tailscale, fs::Permissions::from_mode(0o750))?;
    fs::write(
        "/work/tools/mv",
        r#"#!/bin/sh
set -eu
if [ "$3" = /usr/local/bin/rex ]; then
    [ -x /usr/local/bin/rex-net-pair ] && [ -x /usr/local/bin/rex-net-tailscale ] || exit 40
    if [ -f /work/other ]; then
        /usr/bin/mv -fT /work/other /usr/local/bin/rex-net-pair
    fi
    printf 'reject' >/work/rejected
    exit 17
fi
exec /usr/bin/mv "$@"
"#,
    )?;
    fs::set_permissions("/work/tools/mv", fs::Permissions::from_mode(0o700))?;
    for replaced in [false, true] {
        if replaced {
            fs::write("/work/other", b"separate replacement")?;
        }
        let plan = manage::look(&mut machine, true).await.map_err(|e| e.why)?.update_plan(Some(Channel::Snapshot))?;
        let failed = upgrade::apply(&mut machine, &plan, true, &cancel, &mut |_| {}).await.unwrap_err();
        assert!(failed.why.contains("installing Rex") && failed.why.contains("exit 17"));
        assert_eq!(fs::read("/work/rejected")?, b"reject");
        fs::remove_file("/work/rejected")?;
        assert_eq!(digest(EXE)?, original);
        assert_eq!(fs::read(SETTINGS)?, settings);
        assert!(fs::read(&tailscale)? == b"original helper", "The old executable was left with the staged helper");
        assert_eq!(fs::metadata(&tailscale)?.permissions().mode() & 0o777, 0o750);
        if replaced {
            assert!(fs::read(&pair)? == b"separate replacement");
            fs::remove_file(&pair)?;
        } else {
            assert!(!pair.exists(), "The failed installation left a new network helper");
        }
    }
    assert_eq!(machine.writes, 3);
    fs::remove_file("/work/tools/mv")?;
    eprintln!("PASS interrupted helper replacement restored the prior helper and preserved a separate change");

    let plan = manage::look(&mut machine, true).await.map_err(|e| e.why)?.update_plan(Some(Channel::Snapshot))?;
    let updated = upgrade::apply(&mut machine, &plan, true, &cancel, &mut |_| {}).await.map_err(|e| e.why)?;
    assert_eq!(machine.writes, 4);
    assert_eq!(updated.upgrade.commit, COMMIT);
    assert_eq!(updated.upgrade.activation(), Activation::Unverified);
    let backup = Path::new(updated.upgrade.recovery.as_deref().ok_or("Missing system recovery path")?);
    assert_eq!(digest(backup.join("rex"))?, original);
    assert_eq!(fs::read(backup.join("etc/rex/init.lua"))?, settings);
    for name in ["rex", "rex-net-pair", "rex-net-tailscale"] {
        assert_eq!(digest(installed.join(name))?, digest(expected.join(name))?);
    }
    assert_eq!(fs::read_link(installed.join("rex-open"))?, Path::new("rex"));

    let revert = manage::look(&mut machine, true).await.map_err(|e| e.why)?.update_plan(Some(Channel::Stable))?;
    assert!(revert.downgrade);
    assert_eq!(revert.candidate.sha256, PREVIOUS[0].2);
    assert!(upgrade::apply(&mut machine, &revert, false, &cancel, &mut |_| {}).await.is_err());
    assert_eq!(machine.writes, 4);
    let restored = upgrade::apply(&mut machine, &revert, true, &cancel, &mut |_| {}).await.map_err(|e| e.why)?;
    assert_eq!(machine.writes, 5);
    assert_eq!(restored.upgrade.version, PREVIOUS[0].0);
    assert_eq!(digest(EXE)?, original);
    let next = Path::new(restored.upgrade.recovery.as_deref().ok_or("Missing second recovery path")?);
    assert_ne!(backup, next);
    assert_eq!(digest(next.join("rex"))?, digest(expected.join("rex"))?);
    assert_eq!(fs::read(SETTINGS)?, settings);
    assert_eq!(fs::read(installed.join("rex-net-custom"))?, b"keep");
    eprintln!("PASS system archive damage refusal, helper replacement and separately approved return");
    fs::write("/work/passed", b"ok")?;
    Ok(())
}

#[test]
#[ignore = "needs the verified stable and snapshot archives in OLO_REX_UPGRADE_PINS and unprivileged Bubblewrap"]
fn verified_system_tarball_replacement_and_return() -> Result {
    if env::current_exe()? == Path::new("/suite") {
        assert_eq!(env::var("REX_UPGRADE_FIXTURE")?, PREVIOUS[0].0);
        assert_eq!(env::var("HOME")?, HOME);
        assert_eq!(unsafe { libc::geteuid() }, 0);
        // Refuse the inner branch unless the installation, settings and
        // backups are the scratch directories mounted by this fixture.
        use std::os::unix::fs::MetadataExt as _;
        for (guest, scratch) in [("/usr/local/bin", "/work/bin"), ("/etc", "/work/etc"), ("/var/backups/olo-rex", "/work/backup")] {
            let (a, b) = (fs::metadata(guest)?, fs::metadata(scratch)?);
            assert!(a.is_dir() && (a.dev(), a.ino()) == (b.dev(), b.ino()));
        }
        assert!(fs::read_dir("/work/bin")?.next().is_none());
        return tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(archive_replacement());
    }
    let pins = PathBuf::from(env::var_os("OLO_REX_UPGRADE_PINS").ok_or("Set OLO_REX_UPGRADE_PINS")?).canonicalize()?;
    outer(&pins, PREVIOUS[0].0, TARBALL)
}
