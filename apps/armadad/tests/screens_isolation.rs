//! Per-agent screen isolation end-to-end on a scratch `olo-armadad` daemon:
//! 1. With an isolating `olo-screen` stand-in that honours `OLO_SCREENS_STATE` and
//!    `XDG_RUNTIME_DIR` (the real `olo-screen` binary itself is tested end-to-end in
//!    `apps/screen/tests/screens_state_isolation.rs` using `CARGO_BIN_EXE_olo-screen`, so
//!    `jato dev test -p olo-armadad` and `jato dev test -p olo-screen` each pass standalone in any
//!    order), two agents keep same-named screens (`same`) isolated from each other and from
//!    the account's own screens folder (`$HOME/.local/state/olo/screens`), across `list`,
//!    `rename`, and `stop`.
//! 2. With a stale pre-`5fcf3ed2f` `olo-screen` that ignores `OLO_SCREENS_STATE` and always
//!    reads `$HOME/.local/state/olo/screens`, the daemon fails closed for agent screen
//!    operations (never duplicating the account's screens under every agent, refusing
//!    create/stop/paste-secret with a plain-words message naming the installed build, and
//!    withholding the stale desktop `bin` from agents' `PATH`).

#[path = "../src/test_dir.rs"]
mod test_dir;

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use olo_armada_proto::{
    AgentManifest, AgentScreenState, AgentScreenSummary, AuthLevel, CallerContext, CliKind, RemoteScreenInfo, Request, ResponseData, RpcEnvelope, RpcReply, ServerPush, TERMINAL_ROLE, UserIdentity,
};

/// Upper bound guarding wait loops against a hang (never a timing assertion).
const HANG_GUARD: Duration = Duration::from_secs(60);

#[test]
fn guarded_fill_distinguishes_no_daemon_from_a_lost_reply() {
    let dir = test_dir::TestDir::within("fill-reply", 107 - "/d.sock".len());
    let sock = dir.join("d.sock");
    let fill = || {
        Command::new(env!("CARGO_BIN_EXE_oa"))
            .args(["screen", "fill", "garden", "test-item", "--window", "1", "--name", "Password", "--json"])
            .env_clear()
            .env("HOME", &*dir)
            .env("OLO_ARMADA_SOCK", &sock)
            .output()
            .unwrap()
    };

    let offline = fill();
    let error: serde_json::Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(offline.status.code(), Some(1));
    assert!(error["error"].as_str().is_some_and(|text| text.contains("olo-armadad")));
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let daemon = std::thread::spawn(move || {
        let by = Instant::now() + HANG_GUARD;
        let (connection, _) = loop {
            match listener.accept() {
                Ok(peer) => break peer,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < by, "guarded fill did not open the fixture socket");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept guarded fill: {e}"),
            }
        };
        connection.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut line = String::new();
        BufReader::new(connection).read_line(&mut line).unwrap();
        assert!(line.ends_with('\n') && line.contains("screen_guarded_vault_fill"));
    });
    let lost = fill();
    daemon.join().unwrap();
    assert_eq!(lost.status.code(), Some(3));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&lost.stdout).unwrap(), serde_json::json!({"confirmed":null,"reason":"delivery_unknown"}));
}

/// A child `olo-session` stand-in (`sleep 600` invoked through a symlink named `olo-session`
/// in its own process group) representing a live screen session for `olo-screen list` and
/// `olo-screen stop` without needing a compositor.
struct FakeSession {
    child: Child,
}

impl FakeSession {
    fn spawn(session_bin: &Path, rt: &Path, screen_name: &str) -> Self {
        let mut cmd = Command::new(session_bin);
        cmd.arg("600")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_RUNTIME_DIR", rt)
            .env("OLO_SCREEN", screen_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Own session/pgid so `olo-screen stop`'s `-pgid` cleanup only ever targets this child.
        // SAFETY: `setsid()` is async-signal-safe with no preconditions.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self { child: cmd.spawn().expect("spawn fake olo-session") }
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ScratchDaemon {
    child: Child,
    dir: test_dir::TestDir,
    home: PathBuf,
    runtime: PathBuf,
    sock: PathBuf,
}

impl Drop for ScratchDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl ScratchDaemon {
    fn start(tag: &str, install_desktop: impl FnOnce(&Path)) -> Self {
        let dir = test_dir::TestDir::new(tag);
        let home = dir.join("h");
        let state = dir.join("s");
        let runtime = dir.join("rt");
        let desktop = home.join(".local/share/olo/desktop");
        for d in [&home, &state, &runtime, &desktop.join("bin"), &desktop.join("share/olo")] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
        }
        install_desktop(&desktop);
        let sock = state.join("armadad.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .arg("daemon")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("USER", "dana")
            .env("LOGNAME", "dana")
            .env("OLO_ARMADA_STATE_DIR", &state)
            .env("OLO_ARMADA_SOCK", &sock)
            .env("XDG_RUNTIME_DIR", &runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn scratch olo-armadad");
        let daemon = Self { child, dir, home, runtime, sock };
        let by = Instant::now() + HANG_GUARD;
        while daemon.ask(Request::DaemonStatus).is_none_or(|r| !r.ok) {
            assert!(Instant::now() < by, "scratch daemon never answered");
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    fn ask(&self, request: Request) -> Option<RpcReply> {
        let user = UserIdentity {
            handle: "dana".into(),
            email: String::new(),
            display_name: "dana".into(),
            // SAFETY: `getuid()` has no preconditions.
            auth_level: AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } },
        };
        olo_armadad::server::unix_rpc(&self.sock, &RpcEnvelope { id: 1, caller: CallerContext { user: Some(user), ..Default::default() }, request }).ok()
    }

    fn start_agent(&self, handle: &str) -> [String; 3] {
        self.start_in("p", handle, None)
    }

    fn start_in(&self, tree: &str, handle: &str, role: Option<&str>) -> [String; 3] {
        let _ = self.ask(Request::ProjectCreate { name: tree.into(), root_cwd: self.dir.to_string_lossy().into_owned(), make_folder: false, accent: None });
        let env_file = self.dir.join(format!("{tree}-{handle}.env"));
        let mut m = AgentManifest::minimal(tree, handle, CliKind::Command, self.dir.to_str().unwrap());
        m.role = role.map(str::to_owned);
        if role == Some(TERMINAL_ROLE) {
            m.owner_label = Some("dana".into());
        }
        m.flags = vec!["/bin/sh".into(), "-c".into(), format!("printf '%s\\n' \"$PATH\" \"${{OLO_SCREENS_STATE-unset}}\" \"$XDG_RUNTIME_DIR\" end > {}; sleep 600", env_file.display())];
        let made = self.ask(Request::AgentUpsert { manifest: m, start_now: true }).expect("daemon answers AgentUpsert");
        assert!(made.ok, "{handle} failed to start: {:?}", made.error);
        let by = Instant::now() + HANG_GUARD;
        loop {
            if let Ok(text) = std::fs::read_to_string(&env_file)
                && text.ends_with("end\n")
            {
                let mut lines = text.lines().map(str::to_owned);
                return std::array::from_fn(|_| lines.next().unwrap_or_default());
            }
            assert!(Instant::now() < by, "{handle}.env never written");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn oa_list(&self, args: &[&str]) -> RpcReply {
        let out = Command::new(env!("CARGO_BIN_EXE_oa"))
            .args(["list", "--json"])
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("USER", "dana")
            .env("LOGNAME", "dana")
            .env("OLO_ARMADA_STATE_DIR", self.dir.join("s"))
            .env("OLO_ARMADA_SOCK", &self.sock)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .stdin(Stdio::null())
            .output()
            .expect("run oa list --json");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).expect("oa listed agents as JSON")
    }
}

fn seed_stopped_screen(screens_root: &Path, name: &str) {
    let dir = screens_root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("screen.json"), r#"{"width":1280,"height":800,"scale":1.0}"#).unwrap();
}

fn write_runtime_screen(rt: &Path, name: &str, pid: i32, started: u64) {
    let dir = rt.join("olo-screens");
    std::fs::create_dir_all(&dir).unwrap();
    let sock = rt.join(format!("{name}.sock"));
    let json = serde_json::json!({
        "name": name,
        "wayland_display": format!("wayland-{name}"),
        "olo_socket": sock,
        "pid": pid,
        "width": 1280,
        "height": 800,
        "scale": 1.0,
        "sound": false,
        "started": started,
    });
    std::fs::write(dir.join(format!("{name}.json")), serde_json::to_vec(&json).unwrap()).unwrap();
}

/// Install a self-contained isolating `olo-screen` stand-in into `desktop/bin/olo-screen`
/// so `jato dev test -p olo-armadad` never depends on another package's build artifacts.
/// Supports `list`, `rename NAME TITLE`, and `stop NAME` honouring `OLO_SCREENS_STATE` and
/// `XDG_RUNTIME_DIR/olo-screens`, and carries the `OLO_SCREENS_STATE` marker probed by
/// `ScreenManager`. (The real `olo-screen` binary is tested directly in
/// `apps/screen/tests/screens_state_isolation.rs` via `CARGO_BIN_EXE_olo-screen`.)
fn install_isolating_olo_screen(desktop: &Path) {
    let script = r#"#!/bin/sh
# Marker checked by ScreenManager: OLO_SCREENS_STATE / type NAME --stdin
set -eu
root="${OLO_SCREENS_STATE:-$HOME/.local/state/olo/screens}"
rt="${XDG_RUNTIME_DIR:-/tmp}/olo-screens"
cmd="${1:-}"
case "$cmd" in
  rename)
    name="$2"
    title="$3"
    mkdir -p "$root/$name"
    printf '{"width":1280,"height":800,"scale":1.0,"title":"%s"}\n' "$title" > "$root/$name/screen.json"
    ;;
  stop)
    name="$2"
    desc="$rt/$name.json"
    if [ -f "$desc" ]; then
      pid=$(sed -n 's/.*"pid":[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$desc" | head -n 1)
      rm -f "$desc"
      if [ -n "${pid:-}" ]; then
        kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
      fi
    fi
    ;;
  list)
    printf '['
    first=1
    if [ -d "$root" ]; then
      for d in "$root"/*; do
        [ -f "$d/screen.json" ] || continue
        name=$(basename "$d")
        title=$(sed -n 's/.*"title":[[:space:]]*"\([^"]*\)".*/\1/p' "$d/screen.json" | head -n 1)
        state="stopped"
        if [ -f "$rt/$name.json" ]; then
          pid=$(sed -n 's/.*"pid":[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$rt/$name.json" | head -n 1)
          if [ -n "${pid:-}" ] && kill -0 "$pid" 2>/dev/null; then
            state="running"
          fi
        fi
        [ "$first" -eq 1 ] || printf ','
        first=0
        if [ -n "${title:-}" ]; then
          printf '{"name":"%s","title":"%s","state":"%s","width":1280,"height":800,"scale":1.0}' "$name" "$title" "$state"
        else
          printf '{"name":"%s","state":"%s","width":1280,"height":800,"scale":1.0}' "$name" "$state"
        fi
      done
    fi
    printf ']\n'
    ;;
esac
"#;
    let bin = desktop.join("bin/olo-screen");
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(desktop.join("share/olo/version"), "2026.12.10-testbuild\n").unwrap();
}

fn run_olo_screen(bin: &Path, home: &Path, rt: &Path, screens_state: Option<&Path>, args: &[&str]) -> String {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("USER", "dana")
        .env("XDG_RUNTIME_DIR", rt)
        .stdin(Stdio::null());
    if let Some(state) = screens_state {
        cmd.env("OLO_SCREENS_STATE", state);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "olo-screen {args:?} failed ({:?}): stdout={} stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn two_agents_keep_same_named_screens_apart_on_scratch_daemon() {
    let daemon = ScratchDaemon::start("isolated", install_isolating_olo_screen);

    // Seed an account-level stopped screen in the made-up home (never touching the real account).
    let acct_screens = daemon.home.join(".local/state/olo/screens");
    seed_stopped_screen(&acct_screens, "account-only");

    let [a_path, a_state, a_rt] = daemon.start_agent("a");
    let [b_path, b_state, b_rt] = daemon.start_agent("b");
    let desktop_bin = daemon.home.join(".local/share/olo/desktop/bin").display().to_string();
    assert!(a_path.split(':').any(|p| p == desktop_bin), "agent a missing current desktop/bin on PATH: {a_path}");
    assert!(b_path.split(':').any(|p| p == desktop_bin), "agent b missing current desktop/bin on PATH: {b_path}");
    assert_ne!(a_state, "unset");
    assert_ne!(b_state, "unset");
    assert_ne!(a_state, b_state);

    let (a_state_dir, b_state_dir) = (PathBuf::from(&a_state), PathBuf::from(&b_state));
    let (a_rt_dir, b_rt_dir) = (PathBuf::from(&a_rt), PathBuf::from(&b_rt));
    seed_stopped_screen(&a_state_dir, "same");
    seed_stopped_screen(&b_state_dir, "same");

    // Start one harmless `olo-session` stand-in per agent so both have a live `same` screen.
    let session_bin = daemon.dir.join("olo-session");
    std::os::unix::fs::symlink("/bin/sleep", &session_bin).unwrap();
    let mut sess_a = FakeSession::spawn(&session_bin, &a_rt_dir, "same");
    let mut sess_b = FakeSession::spawn(&session_bin, &b_rt_dir, "same");
    write_runtime_screen(&a_rt_dir, "same", sess_a.pid(), 1_796_900_001);
    write_runtime_screen(&b_rt_dir, "same", sess_b.pid(), 1_796_900_002);

    // Rename each agent's `same` in its own environment.
    let installed_bin = daemon.home.join(".local/share/olo/desktop/bin/olo-screen");
    run_olo_screen(&installed_bin, &daemon.home, &a_rt_dir, Some(&a_state_dir), &["rename", "same", "Agent A"]);
    run_olo_screen(&installed_bin, &daemon.home, &b_rt_dir, Some(&b_state_dir), &["rename", "same", "Agent B"]);

    // Direct `olo-screen list` in each environment shows only that environment's own screen.
    let cli_a: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &daemon.home, &a_rt_dir, Some(&a_state_dir), &["list"])).unwrap();
    let cli_b: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &daemon.home, &b_rt_dir, Some(&b_state_dir), &["list"])).unwrap();
    let cli_acct: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &daemon.home, &daemon.runtime, None, &["list"])).unwrap();
    assert_eq!(cli_a.as_array().unwrap().len(), 1, "agent a saw leaked screens: {cli_a}");
    assert_eq!((cli_a[0]["name"].as_str(), cli_a[0]["state"].as_str(), cli_a[0]["title"].as_str()), (Some("same"), Some("running"), Some("Agent A")));
    assert_eq!(cli_b.as_array().unwrap().len(), 1, "agent b saw leaked screens: {cli_b}");
    assert_eq!((cli_b[0]["name"].as_str(), cli_b[0]["state"].as_str(), cli_b[0]["title"].as_str()), (Some("same"), Some("running"), Some("Agent B")));
    assert_eq!(cli_acct.as_array().unwrap().len(), 1, "account folder saw agent screens: {cli_acct}");
    assert_eq!((cli_acct[0]["name"].as_str(), cli_acct[0]["state"].as_str()), (Some("account-only"), Some("stopped")));

    // Daemon `ScreenList` lists each agent's own `same` (running, distinct `screens_state`)
    // plus `account-only` once as no one's.
    let by = Instant::now() + HANG_GUARD;
    let screens = loop {
        let Some(ResponseData::Screens(screens)) = daemon.ask(Request::ScreenList).and_then(|r| r.data) else { panic!("no screens reply") };
        let has_a = screens.iter().any(|s| s.assigned_agent.as_deref() == Some("a") && s.screen_id.starts_with("same@") && s.running);
        let has_b = screens.iter().any(|s| s.assigned_agent.as_deref() == Some("b") && s.screen_id.starts_with("same@") && s.running);
        if (has_a && has_b) || Instant::now() > by {
            break screens;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(screens.len(), 3, "expected exactly a's same, b's same, and account-only: {screens:?}");
    let screen_a = screens.iter().find(|s| s.assigned_agent.as_deref() == Some("a")).expect("a's screen");
    let screen_b = screens.iter().find(|s| s.assigned_agent.as_deref() == Some("b")).expect("b's screen");
    let account_only: Vec<_> = screens.iter().filter(|s| s.screen_id == "account-only").collect();
    assert_eq!(account_only.len(), 1, "account-only must be listed once: {screens:?}");
    assert_eq!((account_only[0].assigned_agent.as_deref(), account_only[0].tree_id.as_deref(), account_only[0].running), (None, None, false));
    assert_eq!((screen_a.name.as_str(), screen_a.screens_state.as_deref(), screen_a.running), ("Agent A", Some(a_state.as_str()), true));
    assert_eq!((screen_b.name.as_str(), screen_b.screens_state.as_deref(), screen_b.running), ("Agent B", Some(b_state.as_str()), true));

    // Stopping agent `a`'s `same` through the daemon invokes `olo-screen stop same` in
    // `a`'s run, stopping only `a`'s session and leaving `b`'s `same` running and untouched.
    let stop_reply = daemon.ask(Request::ScreenStop { screen_id: screen_a.screen_id.clone() }).expect("daemon answers ScreenStop");
    assert!(stop_reply.ok, "stopping a's screen failed: {:?}", stop_reply.error);
    let stopped_by = Instant::now() + HANG_GUARD;
    while sess_a.is_alive() && Instant::now() < stopped_by {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!sess_a.is_alive(), "agent a's olo-session was not stopped by ScreenStop");
    assert!(sess_b.is_alive(), "stopping agent a's `same` killed agent b's `same`");
    assert!(!a_rt_dir.join("olo-screens/same.json").exists(), "agent a's runtime descriptor still exists after stop");
    assert!(b_rt_dir.join("olo-screens/same.json").is_file(), "agent b's runtime descriptor disappeared");
    assert!(acct_screens.join("account-only/screen.json").is_file(), "account-only was disturbed");

    let Some(ResponseData::Screens(after)) = daemon.ask(Request::ScreenList).and_then(|r| r.data) else { panic!("no screens reply after stop") };
    let after_a = after.iter().find(|s| s.assigned_agent.as_deref() == Some("a")).expect("a's stopped screen");
    let after_b = after.iter().find(|s| s.assigned_agent.as_deref() == Some("b")).expect("b's running screen");
    assert!(!after_a.running, "a's screen should now be stopped: {after_a:?}");
    assert!(after_b.running, "b's screen should still be running: {after_b:?}");
    assert_eq!(after.iter().filter(|s| s.screen_id == "account-only").count(), 1, "account-only must still be listed once: {after:?}");
}

#[test]
fn running_screen_ownership_is_shared_by_push_and_oa_list() {
    let daemon = ScratchDaemon::start("rows", install_isolating_olo_screen);
    let mut push_sock = UnixStream::connect(&daemon.sock).unwrap();
    push_sock.write_all(b"SUBSCRIBE_PUSH\n").unwrap();
    let mut pushes = BufReader::new(push_sock);
    let account = daemon.home.join(".local/state/olo/screens");
    seed_stopped_screen(&account, "account-only");

    let [_, a_state, a_rt] = daemon.start_in("p", "builder", None);
    let [_, b_state, _] = daemon.start_in("q", "builder", None);
    let [_, _, term_rt] = daemon.start_in("p", "terminal", Some(TERMINAL_ROLE));
    daemon.start_in("q", "idle", None);
    seed_stopped_screen(Path::new(&a_state), "same");
    seed_stopped_screen(Path::new(&b_state), "same");
    seed_stopped_screen(&account, "same");
    let session_bin = daemon.dir.join("olo-session");
    std::os::unix::fs::symlink("/bin/sleep", &session_bin).unwrap();
    let a = FakeSession::spawn(&session_bin, Path::new(&a_rt), "same");
    let terminal = FakeSession::spawn(&session_bin, Path::new(&term_rt), "same");
    // Creating the run descriptors is the same filesystem event a screen start produces.
    write_runtime_screen(Path::new(&a_rt), "same", a.pid(), 1_796_900_001);
    write_runtime_screen(Path::new(&term_rt), "same", terminal.pid(), 1_796_900_002);

    let complete = |screens: &[RemoteScreenInfo]| screens.iter().filter(|s| s.running && s.tree_id.as_deref() == Some("p") && s.name == "same").count() == 2;
    let deadline = Instant::now() + HANG_GUARD;
    let pushed = loop {
        pushes.get_ref().set_read_timeout(Some(deadline.checked_duration_since(Instant::now()).expect("no screen update in hang guard"))).unwrap();
        let mut line = String::new();
        assert_ne!(pushes.read_line(&mut line).expect("wait for screen ownership push"), 0);
        if let Ok(ServerPush::ScreensUpdated(screens)) = serde_json::from_str(&line)
            && complete(&screens)
        {
            break screens;
        }
    };
    let owner_screen = |tree: &str, handle: &str| {
        let mut matches = pushed.iter().filter(|s| s.tree_id.as_deref() == Some(tree) && s.assigned_agent.as_deref() == Some(handle));
        let screen = matches.next().unwrap_or_else(|| panic!("no screen under {tree}/{handle} in {pushed:?}"));
        assert!(matches.next().is_none(), "a screen was duplicated under {tree}/{handle}");
        screen
    };
    let (builder, other, term) = (owner_screen("p", "builder"), owner_screen("q", "builder"), owner_screen("p", "terminal"));
    assert!(pushed.iter().any(|s| s.screen_id == "account-only" && s.assigned_agent.is_none() && s.tree_id.is_none()));
    assert!(builder.running && term.running && !other.running);
    assert_ne!(builder.screen_id, term.screen_id);
    let Some(ResponseData::Screens(listed)) = daemon.ask(Request::ScreenList).and_then(|r| r.data) else { panic!("no screen list") };
    assert!(listed.iter().any(|s| s.screen_id == term.screen_id && s.assigned_agent == term.assigned_agent && s.tree_id == term.tree_id));

    let expected = |s: &RemoteScreenInfo, state: AgentScreenState| vec![AgentScreenSummary { screen_id: s.screen_id.clone(), name: "same".into(), state, width: 1280, height: 800 }];
    let Some(ResponseData::Agents(all)) = daemon.oa_list(&[]).data else { panic!("no oa list") };
    let screens =
        |tree: &str, handle: &str| all.iter().find(|a| a.tree_id == tree && a.handle == handle).unwrap_or_else(|| panic!("missing {tree}/{handle}")).screens.as_ref().expect("oa list omitted screens");
    assert_eq!(*screens("p", "builder"), expected(builder, AgentScreenState::Running));
    assert_eq!(*screens("p", "terminal"), expected(term, AgentScreenState::Running));
    assert_eq!(*screens("q", "builder"), expected(other, AgentScreenState::Stopped));
    assert!(screens("q", "idle").is_empty());
    let Some(ResponseData::Agents(q)) = daemon.oa_list(&["--tree", "q"]).data else { panic!("no project-specific oa list") };
    assert_eq!(q.len(), 2);
    assert_eq!(q.iter().find(|a| a.handle == "builder").unwrap().screens, Some(expected(other, AgentScreenState::Stopped)));
    let Some(ResponseData::Agents(plain)) = daemon.ask(Request::AgentList { tree_id: None, tag: None, include_screens: false }).and_then(|r| r.data) else { panic!("no agent list") };
    assert!(plain.iter().all(|a| a.screens.is_none()));
}

#[test]
fn stale_olo_screen_fails_closed_and_never_duplicates_account_screens() {
    let daemon = ScratchDaemon::start("stale", |desktop| {
        // Mimic the pre-5fcf3ed2f `2026.12.07-084b6a61` `olo-screen` binary: contains NO
        // `OLO_SCREENS_STATE`, ignores any per-agent folder, and always lists `$HOME/.local/state/olo/screens`.
        let stale_script = concat!(
            "#!/bin/sh\n",
            "if [ \"$1\" = list ]; then\n",
            "  root=\"$HOME/.local/state/olo/screens\"\n",
            "  printf '['\n",
            "  first=1\n",
            "  for d in \"$root\"/*; do\n",
            "    [ -f \"$d/screen.json\" ] || continue\n",
            "    name=$(basename \"$d\")\n",
            "    [ \"$first\" -eq 1 ] || printf ','\n",
            "    first=0\n",
            "    printf '{\"name\":\"%s\",\"state\":\"stopped\",\"width\":1280,\"height\":800,\"scale\":1.0}' \"$name\"\n",
            "  done\n",
            "  printf ']\\n'\n",
            "  exit 0\n",
            "fi\n",
            "exit 0\n",
        );
        let bin = desktop.join("bin/olo-screen");
        std::fs::write(&bin, stale_script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(desktop.join("share/olo/version"), "2026.12.07-084b6a61\n").unwrap();
    });

    // Seed two stopped screens in the made-up account folder.
    let acct_screens = daemon.home.join(".local/state/olo/screens");
    seed_stopped_screen(&acct_screens, "acct-one");
    seed_stopped_screen(&acct_screens, "acct-two");

    let [a_path, _, a_rt] = daemon.start_agent("a");
    let [b_path, _, _] = daemon.start_agent("b");

    // 1. Stale desktop/bin must NOT be put on agents' PATH.
    let desktop_bin = daemon.home.join(".local/share/olo/desktop/bin").display().to_string();
    assert!(!a_path.split(':').any(|p| p == desktop_bin), "stale desktop/bin was placed on agent a's PATH: {a_path}");
    assert!(!b_path.split(':').any(|p| p == desktop_bin), "stale desktop/bin was placed on agent b's PATH: {b_path}");

    // 2. ScreenList must list each account screen ONCE as no one's, never duplicated under `a` or `b`.
    let Some(ResponseData::Screens(screens)) = daemon.ask(Request::ScreenList).and_then(|r| r.data) else {
        panic!("daemon did not return ScreenList");
    };
    let agent_screens: Vec<_> = screens.iter().filter(|s| s.assigned_agent.is_some()).collect();
    assert!(agent_screens.is_empty(), "stale olo-screen leaked account screens under running agents: {agent_screens:?}");
    let mut names: Vec<&str> = screens.iter().map(|s| s.screen_id.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["acct-one", "acct-two"], "expected each account screen exactly once: {screens:?}");
    assert!(screens.iter().all(|s| s.assigned_agent.is_none() && s.tree_id.is_none() && !s.running), "unexpected ownership on account screens: {screens:?}");

    // 3. Agent screen actions fail closed with a plain-words message naming the installed build.
    let expected_refusal = "Olo on this host (v2026.12.07) keeps every agent's screens in the account's folder: press Update in Olo Agent Armada (or Agent Screens \u{25b8} Update)";

    let create = daemon
        .ask(Request::ScreenCreate { name: "qa".into(), width: 1280, height: 800, assign_agent: Some("a".into()), initial_command: None })
        .expect("daemon answers ScreenCreate");
    assert!(!create.ok, "ScreenCreate succeeded with stale olo-screen");
    let err = create.error.as_deref().unwrap_or("");
    assert_eq!(err, expected_refusal, "unexpected ScreenCreate refusal: {err:?}");

    let run_id = Path::new(&a_rt).file_name().expect("a's run id").to_string_lossy().into_owned();
    let target = format!("qa@{run_id}");

    let stop = daemon.ask(Request::ScreenStop { screen_id: target.clone() }).expect("daemon answers ScreenStop");
    assert!(!stop.ok, "ScreenStop succeeded with stale olo-screen");
    let err = stop.error.as_deref().unwrap_or("");
    assert_eq!(err, expected_refusal, "unexpected ScreenStop refusal: {err:?}");

    let paste = daemon
        .ask(Request::ScreenPasteSecret { tree_id: "p".into(), handle: "a".into(), screen_id: target.clone(), op_ref: "op://Test/Item/pass".into(), secret_value: Some("test-secret".into()) })
        .expect("daemon answers ScreenPasteSecret");
    assert!(!paste.ok, "ScreenPasteSecret succeeded with stale olo-screen");
    assert_eq!(paste.error_code.as_deref(), Some("screen_fill_find_required"));

    // A client using the new tag gets the helper refusal before the
    // daemon even looks up the Vault item.
    let reply = daemon
        .ask(Request::ScreenGuardedVaultFill {
            screen_id: target,
            item_id: "missing-fixture-item".into(),
            field: "password".into(),
            destination: olo_armada_proto::ScreenFillDestination::Find(olo_screen_fill_wire::Find { window: 1, role: Some("PasswordInput".into()), name: None }),
        })
        .expect("daemon answers a guarded fill");
    assert!(matches!(reply.data, Some(ResponseData::ScreenFillReport(report)) if report.reason == Some(olo_screen_fill_wire::Refusal::Unsupported) && report.confirmed == 0));
}
