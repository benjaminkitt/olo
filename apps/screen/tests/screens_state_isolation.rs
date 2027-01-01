//! The real `olo-screen` binary built from this tree (`CARGO_BIN_EXE_olo-screen`) honours
//! `OLO_SCREENS_STATE`, keeping two agents' same-named screens (`same`) isolated from each
//! other and from the account's own screens folder (`$HOME/.local/state/olo/screens`) across
//! `rename`, `list`, and `stop`, and is recognised as isolating by `olo-armada-core`'s
//! `ScreenManager`.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Upper bound guarding wait loops against a hang (never a timing assertion).
const HANG_GUARD: Duration = Duration::from_secs(60);

/// Harmless `olo-session` stand-in (`sleep 600` invoked through a symlink named `olo-session`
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

fn seed_stopped(root: &Path, name: &str) {
    let dir = root.join(name);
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
fn look_round_trips_a_byte_path_and_refuses_to_misreport_it_in_json() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::{ffi::OsStrExt as _, net::UnixListener};

    let dir = test_dir::with_limit("os-look-", 107 - "/qa.sock".len());
    let root = dir.path();
    let session = root.join("olo-session");
    std::os::unix::fs::symlink("/bin/sleep", &session).unwrap();
    let child = FakeSession::spawn(&session, root, "qa");
    write_runtime_screen(root, "qa", child.pid(), 1);
    let listener = UnixListener::bind(root.join("qa.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let name = std::ffi::OsStr::from_bytes(b"frame-\xff.png");
    let path = root.join(name);
    for json in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_olo-screen"));
        cmd.env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_RUNTIME_DIR", root)
            .current_dir(root)
            .args(["look", "qa", "--window", "42"])
            .arg(name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if json {
            cmd.arg("--json");
        }
        let mut look = cmd.spawn().unwrap();
        let until = Instant::now() + HANG_GUARD;
        while look.try_wait().unwrap().is_none() {
            if let Ok((stream, _)) = listener.accept() {
                assert!(!json, "look took the picture before checking the JSON path");
                stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
                let mut peer = BufReader::new(stream);
                let mut request = String::new();
                peer.read_line(&mut request).unwrap();
                let wire: serde_json::Value = serde_json::from_str(&request).unwrap();
                assert_eq!(wire["path"], serde_json::json!(path.as_os_str().as_bytes()));
                assert_eq!(wire["window"], 42);
                writeln!(peer.get_mut(), "{}", serde_json::to_string(&olo_protocol::Reply::Ok).unwrap()).unwrap();
            }
            assert!(Instant::now() < until, "waiting for look to finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = look.wait_with_output().unwrap();
        if json {
            assert_eq!(output.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&output.stderr).contains("UTF-8"));
        } else {
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(output.stdout, [path.as_os_str().as_bytes(), b"\n"].concat());
        }
    }
}

#[test]
#[ignore = "live: requires an Olo Agent Screens bundle and Google Chrome or Chromium"]
fn headless_chrome_can_prove_the_focused_field_to_guarded_fill() {
    chrome_fill("aria", r#"<input id="email" type="email" aria-label="Your work email">"#, None);
}

#[test]
#[ignore = "live: requires an Olo Agent Screens bundle and Google Chrome or Chromium"]
fn chrome_fill_finds_the_placeholder_inside_an_icon_label() {
    chrome_fill(
        "icon",
        r#"<label><svg width="16" height="16"><rect width="16" height="16"/></svg>
        <input id="email" type="email" placeholder="Your work email" autocomplete="email" value=""></label>"#,
        None,
    );
}

#[test]
#[ignore = "live: requires an Olo Agent Screens bundle and Google Chrome or Chromium"]
fn chrome_fill_uses_the_placeholder_over_the_icon_title() {
    chrome_fill(
        "svg",
        r#"<label><svg width="16" height="16"><title>Envelope</title><rect width="16" height="16"/></svg>
        <input id="email" type="email" placeholder="Your work email"></label>"#,
        None,
    );
}

#[test]
#[ignore = "live: requires an Olo Agent Screens bundle and Google Chrome or Chromium"]
fn chrome_fill_uses_the_placeholder_over_the_tooltip() {
    chrome_fill("title", r#"<input id="email" type="email" title="Enter an address" placeholder="Your work email">"#, None);
}

#[test]
#[ignore = "live: requires an Olo Agent Screens bundle and Google Chrome or Chromium"]
fn chrome_fill_recognizes_an_editable_datalist_input() {
    chrome_fill(
        "list",
        r#"<input id="email" type="email" list="addresses" placeholder="Your work email">
        <datalist id="addresses"><option>dana@example.invalid</option></datalist>"#,
        None,
    );
}

#[test]
#[ignore = "live: requires an Olo Agent Screens bundle and Google Chrome or Chromium"]
fn chrome_fill_refuses_two_fields_with_the_same_displayed_name() {
    chrome_fill(
        "two",
        r#"<label><input id="email" type="email" placeholder="Your work email"></label>
        <input type="email" aria-label="Your work email">"#,
        Some(serde_json::json!({"confirmed": 0, "reason": "ambiguous"})),
    );
}

#[test]
#[ignore = "live: requires an Olo Agent Screens bundle and Google Chrome or Chromium"]
fn chrome_fill_reports_the_focused_label_and_keeps_the_value_private() {
    chrome_fill(
        "label",
        r#"<label><svg width="16" height="16"><title>Envelope</title></svg>Account address<input id="email" type="email" placeholder="Your work email" value="private@example.invalid"></label>"#,
        Some(serde_json::json!({"confirmed": 0, "reason": "no_match", "focused_name": "Account address"})),
    );
}

fn check_chrome_tmpdir(tmpdir: &Path) -> Result<(), usize> {
    // Chrome adds six random bytes to the directory name. Linux needs
    // one of the 108 bytes in sun_path for the terminating NUL.
    let bytes = tmpdir.join("com.google.Chrome.XXXXXX/SingletonSocket").as_os_str().len();
    if bytes > 107 { Err(bytes) } else { Ok(()) }
}

#[test]
fn chrome_socket_limit_counts_bytes_in_the_full_path() {
    let dir = format!("/a{}", "é".repeat(32));
    assert_eq!(check_chrome_tmpdir(Path::new(&dir)), Ok(()));
    assert_eq!(check_chrome_tmpdir(Path::new(&format!("{dir}x"))), Err(108));
}

fn chrome_fill(tag: &str, field: &str, refusal: Option<serde_json::Value>) {
    use olo_screen_fill_wire::{Report, Target};
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;

    let bundled = std::env::var("OLO_TEST_SCREEN_BUNDLE").expect("set to the bundle's bin directory");
    let chrome = std::env::var("OLO_TEST_CHROME").expect("set to the Google Chrome or Chromium executable");
    let tmpdir = std::env::temp_dir();
    if let Err(bytes) = check_chrome_tmpdir(&tmpdir) {
        panic!("TMPDIR is too long for Chrome's socket ({bytes} bytes, 107 at most). Use a shorter TMPDIR.");
    }
    let dir = test_dir::new(&format!("os-{tag}-"));
    let home = dir.path().join("home");
    let rt = dir.path().join("r");
    for folder in [&home, &rt] {
        std::fs::DirBuilder::new().mode(0o700).create(folder).unwrap();
    }
    // Chrome and app_server need short Unix socket paths even under a deep TMPDIR.
    let runtime = std::fs::File::open(rt).unwrap();
    let rt = PathBuf::from(format!("/proc/{}/fd/{}", std::process::id(), runtime.as_raw_fd()));
    // Give the CLI no siblings so it finds olo-session in the complete bundle on PATH.
    let bin = dir.path().join("olo-screen");
    let built = env!("CARGO_BIN_EXE_olo-screen");
    if std::fs::hard_link(built, &bin).is_err() {
        std::fs::copy(built, &bin).unwrap();
    }
    let page = dir.path().join("index.html");
    let html = r#"<!doctype html>
<title>Garden</title>
<style>#email { position:fixed; left:25%; top:25%; width:50%; height:50% }</style>
<form>FIELD<button type="button">Email me a link</button></form>
<input type="password" aria-label="Password">
<script>
  const email = document.querySelector('#email');
  email.addEventListener('focus', () => { document.title = 'Garden focused'; });
  email.addEventListener('input', (event) => {
    if (event.target.value === 'dana@example.invalid') document.title = 'Garden received';
  });
  window.addEventListener('load', () => { document.title = 'Garden sign-in'; });
</script>"#;
    std::fs::write(&page, html.replace("FIELD", field)).unwrap();
    let command = || {
        let mut cmd = Command::new(&bin);
        cmd.env_clear()
            .env("PATH", format!("{bundled}:/usr/bin:/bin"))
            .env("HOME", &home)
            .env("USER", "dana")
            .env("LOGNAME", "dana")
            .env("TMPDIR", &tmpdir)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/no-session-bus", rt.display()))
            .stdin(Stdio::null());
        cmd
    };
    let run = |args: &[&str]| {
        let output = command().args(args).output().unwrap();
        if !output.status.success() {
            let entry = std::fs::read_to_string(rt.join("olo-screens/form.json")).unwrap_or_default();
            let log = std::fs::read_to_string(rt.join("olo-screens/logs/form.log")).unwrap_or_default();
            let bus_log: Vec<_> = log.lines().filter(|line| line.starts_with("olo-bus:") || line.starts_with("olo-session:")).collect();
            panic!(
                "olo-screen {args:?}: {}{}\nScreen entry: {entry}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
                bus_log.join("\n"),
            );
        }
        String::from_utf8(output.stdout).unwrap()
    };
    run(&["start", "form", "--size", "1280x800"]);
    struct Stop(Command);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.args(["stop", "form"]).output();
        }
    }
    let _stop = Stop(command());
    run(&[
        "run",
        "form",
        "--quick",
        &chrome,
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-search-engine-choice-screen",
        "--disable-features=ChromeWhatsNewUI",
        "--disable-background-networking",
        "--ozone-platform=wayland",
        "--force-renderer-accessibility",
        &format!("--user-data-dir={}/profile", home.display()),
        &format!("file://{}", page.display()),
    ]);

    let wait_for_window = |page: &str| {
        let titles = [format!("{page} - Google Chrome"), format!("{page} - Chromium")];
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let windows: Vec<olo_protocol::WindowInfo> = serde_json::from_str(&run(&["windows", "form"])).unwrap();
            // Chrome can publish the page title before its first full
            // frame. A click in that tiny window misses the page.
            if let Some(window) = windows.iter().find(|window| titles.contains(&window.title) && window.focused && window.content.is_some_and(|r| r.width >= 640 && r.height >= 400)) {
                return window.clone();
            }
            if Instant::now() >= deadline {
                let mut details = format!("Chrome did not show {page:?}. Found {} windows.", windows.len());
                for window in windows {
                    let size = window.content.map_or_else(|| "none".to_owned(), |r| format!("{}x{}", r.width, r.height));
                    details.push_str(&format!("\nWindow {} {:?} focused={} content={size}", window.id, window.title, window.focused));
                }
                let program = Path::new(&chrome).file_name().unwrap().to_string_lossy();
                let logs = rt.join("olo-screens/logs");
                let program_log = logs.join("programs/form").join(format!("{program}.log"));
                let program_log = if program_log.is_file() { program_log } else { logs.join(format!("form-{program}.log")) };
                for path in [logs.join("form.log"), program_log] {
                    let log = std::fs::read(&path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_else(|e| e.to_string());
                    let mut tail: Vec<_> = log.lines().rev().take(20).collect();
                    tail.reverse();
                    details.push_str(&format!("\n{}\n{}", path.display(), tail.join("\n")));
                }
                panic!("{details}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let window = wait_for_window("Garden sign-in");
    let content = window.content.unwrap();
    run(&["click", "form", &(content.x + content.width / 2).to_string(), &(content.y + content.height / 2).to_string()]);
    wait_for_window("Garden focused");
    let mut request = serde_json::json!({
        "find": { "window": window.id, "name": "Your work email", "role": "TextInput" },
        "actor": "@dana"
    });
    let args = request.to_string();
    let probe = ["fill-target", "form", &args];
    if let Some(expected) = refusal {
        let result = command().args(probe).output().unwrap();
        assert_eq!(result.status.code(), Some(olo_screen_fill_wire::REFUSED_EXIT));
        let report = serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap();
        assert_eq!(report, expected);
        if let Some(name) = report["focused_name"].as_str() {
            request["find"]["name"] = name.into();
            let target: Target = serde_json::from_str(&run(&["fill-target", "form", &request.to_string()])).unwrap();
            assert_eq!(target.name, name);
            run(&["fill-end", "form", &target.guard]);
        }
        return;
    }
    let target: Target = serde_json::from_str(&run(&probe)).unwrap();
    assert_eq!((target.window, target.role.as_str(), target.name.as_str()), (window.id, "TextInput", "Your work email"));
    let pin = serde_json::json!({ "guard": target.guard, "actor": "@dana" }).to_string();
    let mut fill = command().args(["fill-guarded", "form", &pin]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let value = "dana@example.invalid";
    fill.stdin.take().unwrap().write_all(value.as_bytes()).unwrap();
    let report: Report = serde_json::from_slice(&fill.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(report, Report { confirmed: value.len(), ..Report::default() });
    wait_for_window("Garden received");
}

#[test]
fn real_olo_screen_isolates_same_named_screens_by_olo_screens_state() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_olo-screen"));
    let dir = test_dir::new("os-iso-");
    let home = dir.path().join("home");
    let rt_acct = dir.path().join("rt-acct");
    let rt_a = dir.path().join("rt-a");
    let rt_b = dir.path().join("rt-b");
    let acct_state = home.join(".local/state/olo/screens");
    let state_a = dir.path().join("state-a");
    let state_b = dir.path().join("state-b");
    for d in [&home, &rt_acct, &rt_a, &rt_b, &acct_state, &state_a, &state_b] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
    }

    seed_stopped(&acct_state, "account-only");
    seed_stopped(&state_a, "same");
    seed_stopped(&state_b, "same");

    run_olo_screen(&bin, &home, &rt_a, Some(&state_a), &["rename", "same", "Agent A"]);
    run_olo_screen(&bin, &home, &rt_b, Some(&state_b), &["rename", "same", "Agent B"]);

    let list_a: serde_json::Value = serde_json::from_str(&run_olo_screen(&bin, &home, &rt_a, Some(&state_a), &["list"])).unwrap();
    let list_b: serde_json::Value = serde_json::from_str(&run_olo_screen(&bin, &home, &rt_b, Some(&state_b), &["list"])).unwrap();
    let list_acct: serde_json::Value = serde_json::from_str(&run_olo_screen(&bin, &home, &rt_acct, None, &["list"])).unwrap();

    let rows_a = list_a.as_array().unwrap();
    assert_eq!(rows_a.len(), 1, "agent A saw more than its own screen: {list_a}");
    assert_eq!(rows_a[0]["name"].as_str(), Some("same"));
    assert_eq!(rows_a[0]["title"].as_str(), Some("Agent A"));

    let rows_b = list_b.as_array().unwrap();
    assert_eq!(rows_b.len(), 1, "agent B saw more than its own screen: {list_b}");
    assert_eq!(rows_b[0]["name"].as_str(), Some("same"));
    assert_eq!(rows_b[0]["title"].as_str(), Some("Agent B"));

    let rows_acct = list_acct.as_array().unwrap();
    assert_eq!(rows_acct.len(), 1, "account folder saw an agent screen: {list_acct}");
    assert_eq!(rows_acct[0]["name"].as_str(), Some("account-only"));
    assert!(rows_acct[0].get("title").is_none_or(|v| v.is_null()));
}

#[test]
fn two_agents_with_real_olo_screen_keep_same_named_screens_apart_across_list_rename_and_stop() {
    // Stop checks for sessions without a descriptor too. Private runtime
    // folders alone leave the host's sessions visible in /proc.
    if std::process::id() != 1 {
        let thread = std::thread::current();
        let mut child = Command::new("/usr/bin/unshare")
            .args(["--user", "--map-current-user", "--pid", "--fork", "--mount-proc", "--kill-child"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", thread.name().unwrap(), "--quiet"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let status = test_child::wait(&mut child, Instant::now() + HANG_GUARD);
        let output = child.wait_with_output().unwrap();
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(status.success() && report.contains("1 passed"), "screen isolation in private /proc ({status})\n{report}");
        return;
    }
    assert_eq!(std::fs::read_link("/proc/self").unwrap(), Path::new("1"), "the test must see its own process list");
    let real_bin = PathBuf::from(env!("CARGO_BIN_EXE_olo-screen"));
    let dir = test_dir::new("os-two-agents-");
    let home = dir.path().join("home");
    let state_dir = dir.path().join("armada-state");
    let desktop = home.join(".local/share/olo/desktop");
    let rt_acct = dir.path().join("rt-acct");
    let rt_a = dir.path().join("rt-a");
    let rt_b = dir.path().join("rt-b");
    let acct_state = home.join(".local/state/olo/screens");
    let state_a = dir.path().join("state-a");
    let state_b = dir.path().join("state-b");
    for d in [&home, &state_dir, &desktop.join("bin"), &desktop.join("share/olo"), &rt_acct, &rt_a, &rt_b, &acct_state, &state_a, &state_b] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
    }

    let installed_bin = desktop.join("bin/olo-screen");
    std::os::unix::fs::symlink(&real_bin, &installed_bin).unwrap();
    std::fs::write(desktop.join("share/olo/version"), "2026.12.10-testbuild\n").unwrap();

    // Verify the daemon's own ScreenManager probe recognises the real `olo-screen` binary
    // as supporting per-agent `OLO_SCREENS_STATE` isolation (never failing closed on current).
    let db = Arc::new(olo_armada_core::db::Db::open(state_dir.join("armada.db")).unwrap());
    let mgr = olo_armada_core::screens::ScreenManager::new(db, &home, rt_acct.clone());
    assert!(mgr.isolates_agent_screens(), "ScreenManager failed to recognise real olo-screen's OLO_SCREENS_STATE marker");
    assert!(mgr.bin_dir().is_some(), "ScreenManager withheld current desktop/bin from agent PATH");

    // Seed an account screen plus same-named screens (`same`) in two separate agent state folders.
    seed_stopped(&acct_state, "account-only");
    seed_stopped(&state_a, "same");
    seed_stopped(&state_b, "same");

    let session_bin = dir.path().join("olo-session");
    std::os::unix::fs::symlink("/bin/sleep", &session_bin).unwrap();
    let mut sess_a = FakeSession::spawn(&session_bin, &rt_a, "same");
    let mut sess_b = FakeSession::spawn(&session_bin, &rt_b, "same");
    write_runtime_screen(&rt_a, "same", sess_a.pid(), 1_796_900_001);
    write_runtime_screen(&rt_b, "same", sess_b.pid(), 1_796_900_002);

    run_olo_screen(&installed_bin, &home, &rt_a, Some(&state_a), &["rename", "same", "Agent A"]);
    run_olo_screen(&installed_bin, &home, &rt_b, Some(&state_b), &["rename", "same", "Agent B"]);

    let cli_a: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &home, &rt_a, Some(&state_a), &["list"])).unwrap();
    let cli_b: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &home, &rt_b, Some(&state_b), &["list"])).unwrap();
    let cli_acct: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &home, &rt_acct, None, &["list"])).unwrap();

    assert_eq!(cli_a.as_array().unwrap().len(), 1, "agent a saw leaked screens: {cli_a}");
    assert_eq!((cli_a[0]["name"].as_str(), cli_a[0]["state"].as_str(), cli_a[0]["title"].as_str()), (Some("same"), Some("running"), Some("Agent A")));
    assert_eq!(cli_b.as_array().unwrap().len(), 1, "agent b saw leaked screens: {cli_b}");
    assert_eq!((cli_b[0]["name"].as_str(), cli_b[0]["state"].as_str(), cli_b[0]["title"].as_str()), (Some("same"), Some("running"), Some("Agent B")));
    assert_eq!(cli_acct.as_array().unwrap().len(), 1, "account folder saw agent screens: {cli_acct}");
    assert_eq!((cli_acct[0]["name"].as_str(), cli_acct[0]["state"].as_str()), (Some("account-only"), Some("stopped")));

    // Stop agent a's `same` using the real `olo-screen stop same`: only a's session ends.
    run_olo_screen(&installed_bin, &home, &rt_a, Some(&state_a), &["stop", "same"]);
    let stopped_by = Instant::now() + HANG_GUARD;
    while sess_a.is_alive() && Instant::now() < stopped_by {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!sess_a.is_alive(), "agent a's olo-session was not stopped by real olo-screen stop");
    assert!(sess_b.is_alive(), "stopping agent a's `same` killed agent b's `same`");
    assert!(!rt_a.join("olo-screens/same.json").exists(), "agent a's runtime descriptor still exists after stop");
    assert!(rt_b.join("olo-screens/same.json").is_file(), "agent b's runtime descriptor disappeared");
    assert!(acct_state.join("account-only/screen.json").is_file(), "account-only was disturbed");

    let after_a: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &home, &rt_a, Some(&state_a), &["list"])).unwrap();
    let after_b: serde_json::Value = serde_json::from_str(&run_olo_screen(&installed_bin, &home, &rt_b, Some(&state_b), &["list"])).unwrap();
    assert_eq!((after_a[0]["name"].as_str(), after_a[0]["state"].as_str()), (Some("same"), Some("stopped")));
    assert_eq!((after_b[0]["name"].as_str(), after_b[0]["state"].as_str()), (Some("same"), Some("running")));
}
