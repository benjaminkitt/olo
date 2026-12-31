use super::*;

#[test]
fn a_screen_assignment_does_not_keep_its_last_restart_failure() {
    use std::os::unix::fs::PermissionsExt as _;
    let private = tempfile::tempdir().unwrap();
    let home = private.path();
    let prefix = home.join("tool");
    let program = prefix.join("bin/olo-screen");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    let db = Arc::new(Db::open(home.join("state/armada.db")).unwrap());
    let screens = ScreenManager::with_prefix(db.clone(), home, prefix, home.join("run"));
    let publish = |rows: &str| {
        std::fs::write(&program, format!("#!/bin/sh\nprintf '%s\\n' '{rows}'\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    };
    publish(r#"[{"name":"api","state":"stopped","restart_limit_reached":true}]"#);
    let current = screens.assign("api", Some("builder".into())).unwrap();
    assert_eq!(serde_json::to_value(current).unwrap()["restart_limit_reached"], true);
    let saved = serde_json::to_value(db.list_screens().unwrap()).unwrap();
    assert!(saved[0].get("restart_limit_reached").is_none());
    for state in ["running", "stopped"] {
        let field = if state == "running" { ",\"restart_limit_reached\":true" } else { "" };
        publish(&format!("[{{\"name\":\"api\",\"state\":\"{state}\"{field}}}]"));
        let live = serde_json::to_value(screens.list_checked(true).unwrap()).unwrap();
        assert_eq!(live[0]["assigned_agent"], "builder");
        assert!(live[0].get("restart_limit_reached").is_none());
    }
}

#[test]
fn desktop_screens_work_before_host_setup_and_stay_separate() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let home = root.join("home");
    let managed = default_desktop_prefix(&home);
    let local = home.join(".local");
    let kept = desktop_olo(&home);
    std::fs::write(kept.join("personal.state"), "running").unwrap();
    let engine = ArmadaEngine::open_in(root.join("state"), root.join("daemon.sock"), home.clone(), "dana".into(), root.join("run")).unwrap();
    let screens = &engine.screens;
    assert_eq!(screens.bin_dir(), Some(local.join("bin")));
    assert_eq!(screens.prefix(), managed, "host updates must keep their own destination");
    assert_eq!(screens.installation().release.version.as_deref(), Some("2026.12.25-test"));
    assert!(screens.get("personal").is_some_and(|s| s.running));
    assert!(!managed.exists());
    // Replacing the desktop tool with one that cannot isolate screens must fail closed.
    std::fs::write(local.join("bin/olo-screen"), "#!/bin/sh\nexit 1\n").unwrap();
    assert!(screens.require_agent_screens().is_err());
    assert!(screens.bin_dir().is_none());
    // An older tool can carry only the isolation marker, across a read boundary.
    let mut older = b"#!/bin/sh\n#".to_vec();
    older.resize(64 * 1024 - 4, b' ');
    older.extend_from_slice(b"OLO_SCREENS_STATE\nexit 0\n");
    std::fs::write(local.join("bin/olo-screen"), older).unwrap();
    assert_eq!(screens.bin_dir(), Some(local.join("bin")));
    stand_in_olo(&home);
    assert_eq!(screens.bin_dir(), Some(managed.join("bin")));
}

pub(crate) fn desktop_olo(home: &Path) -> PathBuf {
    let managed = default_desktop_prefix(home);
    let local = home.join(".local");
    let kept = stand_in_olo(home);
    std::fs::rename(managed.join("bin"), local.join("bin")).unwrap();
    std::fs::remove_dir(&managed).unwrap();
    for name in ["olo-session", "olo-app-server", "olo-chrome"] {
        std::fs::copy(local.join("bin/olo-screen"), local.join("bin").join(name)).unwrap();
    }
    std::fs::write(local.join("share/olo/version"), "2026.12.25-test\n").unwrap();
    kept
}

#[test]
fn issue209_session_start_accepts_non_utf8_process_name() {
    let mut stat = b"123 (name)\xff left) S".to_vec();
    for _ in 0..18 {
        stat.extend_from_slice(b" 0");
    }
    stat.extend_from_slice(b" 123456 789");
    assert_eq!(session_start_from_stat(&stat), Some(123456));
}

#[test]
fn issue209_prefix_child_accepts_relative_tmpdir() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("scratch")).unwrap();
    let child = olo_armada_proto::fds::command(std::env::current_exe().unwrap())
        .args(["--exact", "screens::tests::issue209_test_engine_ignores_inherited_screen_prefix", "--nocapture"])
        .current_dir(root.path())
        .env("TMPDIR", "scratch")
        .env_remove("OLO_TEST_SCREEN_PREFIX_CHILD")
        .env_remove("OLO_TEST_SCREEN_PREFIX_ROOT")
        .env_remove("OLO_HOST_DESKTOP")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success() && stdout.contains("1 passed;"), "the prefix test failed under relative TMPDIR:\n{stdout}\n{}", String::from_utf8_lossy(&child.stderr));
}

#[test]
fn issue209_test_engine_ignores_inherited_screen_prefix() {
    const MARKER: &str = "OLO_TEST_SCREEN_PREFIX_CHILD";
    const ROOT: &str = "OLO_TEST_SCREEN_PREFIX_ROOT";
    const NAME: &str = "screens::tests::issue209_test_engine_ignores_inherited_screen_prefix";
    const CHECKED: &str = "private screen prefix checked";
    let args = ["--exact", NAME, "--nocapture"];
    if let Some(parent) = std::env::var_os(MARKER) {
        // SAFETY: getppid takes no arguments and only reads our parent PID.
        let parent_pid = unsafe { libc::getppid() };
        assert_eq!(parent.to_str().and_then(|pid| pid.parse::<i32>().ok()), Some(parent_pid));
        assert_eq!(std::env::args_os().skip(1).collect::<Vec<_>>(), args.map(std::ffi::OsString::from));
        let root = PathBuf::from(std::env::var_os(ROOT).unwrap()).canonicalize().unwrap();
        assert_eq!(std::env::current_dir().unwrap().canonicalize().unwrap(), root);
        assert!(root.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        let inherited = root.join("inherited");
        assert_eq!(PathBuf::from(std::env::var_os("OLO_HOST_DESKTOP").unwrap()).canonicalize().unwrap(), inherited);
        assert_eq!(std::fs::read(inherited.join("bin/olo-screen")).unwrap(), b"sentinel");
        let home = root.join("home");
        let engine = ArmadaEngine::open_in(root.join("state"), root.join("daemon.sock"), home.clone(), "dana".into(), root.join("run")).unwrap();
        assert_eq!(engine.screens.prefix(), home.join(".local/share/olo/desktop"), "test engine chose the inherited screen prefix");
        stand_in_olo(&home);
        assert!(engine.screens.list_checked(true).is_some());
        assert_eq!(std::fs::read(inherited.join("bin/olo-screen")).unwrap(), b"sentinel");
        println!("{CHECKED}");
        return;
    }
    let scratch = std::env::temp_dir().canonicalize().unwrap();
    let dir = tempfile::tempdir_in(&scratch).unwrap();
    let root = dir.path().canonicalize().unwrap();
    let inherited = root.join("inherited");
    std::fs::create_dir_all(inherited.join("bin")).unwrap();
    let inherited = inherited.canonicalize().unwrap();
    std::fs::write(inherited.join("bin/olo-screen"), b"sentinel").unwrap();
    let child = olo_armada_proto::fds::command(std::env::current_exe().unwrap())
        .args(args)
        .current_dir(&root)
        .env(MARKER, std::process::id().to_string())
        .env(ROOT, &root)
        .env("TMPDIR", &scratch)
        .env("OLO_HOST_DESKTOP", &inherited)
        .output()
        .unwrap();
    assert_eq!(std::fs::read(inherited.join("bin/olo-screen")).unwrap(), b"sentinel");
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains("1 passed;") && stdout.contains(CHECKED),
        "the isolated prefix child did not check its fixture:\n{stdout}\n{}",
        String::from_utf8_lossy(&child.stderr)
    );
}

/// Retry `ETXTBSY` when spawning a freshly copied binary alongside other
/// test threads whose `fork()` can briefly inherit the copy's write fd.
fn spawn_copied(cmd: &mut Command) -> std::process::Child {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match cmd.spawn() {
            Ok(child) => return child,
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("spawn copied binary: {e}"),
        }
    }
}

fn prepare_compositor(path: &Path) {
    std::fs::copy("/usr/bin/sleep", path).unwrap();
    // The session shell cannot retry ETXTBSY for its child. Once the
    // kernel runs this copy, all inherited writers have closed.
    assert!(spawn_copied(olo_armada_proto::fds::command(path).arg("0")).wait().unwrap().success());
}

#[test]
fn issue209_stopped_compositor_wait_is_an_interrupted_update() {
    let dir = tempfile::tempdir().unwrap();
    let engine = ArmadaEngine::open_in(dir.path().join("state"), dir.path().join("armada.sock"), dir.path().join("home"), "dana".into(), dir.path().join("run")).unwrap();
    let bin = engine.screens.prefix().join("bin");
    assert_eq!(bin, dir.path().join("home/.local/share/olo/desktop/bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let session = bin.join("olo-session");
    let compositor = bin.join("olo-app-server");
    let ready = dir.path().join("ready");
    let heard = dir.path().join("hup");
    std::fs::copy("/bin/sh", &session).unwrap();
    prepare_compositor(&compositor);
    let mut child = spawn_copied(
            olo_armada_proto::fds::command(&session)
                .args(["-c", "\"$1\" 20 & child=$!; trap 'printf hup > \"$2\"' HUP; trap 'kill \"$child\"; wait \"$child\"; exit 0' TERM; printf ready > \"$3\"; while kill -0 \"$child\" 2>/dev/null; do wait \"$child\" || :; done", "fixture"])
                .arg(&compositor)
                .arg(&heard)
                .arg(&ready)
                .env("XDG_RUNTIME_DIR", engine.screens.runtime())
                .env("OLO_SCREEN", "qa"),
        );
    let pid = child.id();
    let bin = bin.canonicalize().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while (!ready.is_file() || display_server(pid, &bin).is_none()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let screen = RemoteScreenInfo { screen_id: "qa".into(), pid: Some(pid), running: true, ..Default::default() };
    let captured = ScreenSession::capture(&screen, engine.screens.runtime(), &bin);
    let replacement = bin.join("new-compositor");
    std::fs::copy("/usr/bin/sleep", &replacement).unwrap();
    std::fs::rename(replacement, &compositor).unwrap();
    let stop = AtomicBool::new(false);
    let (result, heard_hup) = std::thread::scope(|scope| {
        let stopper = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !heard.is_file() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let heard_hup = heard.is_file();
            std::thread::sleep(Duration::from_millis(250));
            stop.store(true, Ordering::SeqCst);
            heard_hup
        });
        let result = engine.finish_screens_update("fixture", &Actor::default(), "v2026.12.10", vec![ScreenReload { screen, session: captured }], &stop);
        (result, stopper.join().unwrap())
    });
    // SAFETY: this is the child spawned by the fixture above.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    let _ = child.wait();
    assert!(heard_hup, "the pinned session never received its reload signal");
    assert_eq!(result, None, "an interrupted reload was credited as completed");
    assert_eq!(engine.finish_screens_update("fixture", &Actor::default(), "v2026.12.10", Vec::new(), &stop), None);
    stop.store(false, Ordering::SeqCst);
    assert_eq!(engine.finish_screens_update("fixture", &Actor::default(), "v2026.12.10", Vec::new(), &stop), Some(0));
}

#[test]
fn issue209_session_name_follows_the_legacy_executable() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let legacy = bin.join("tabula-session");
    let current = bin.join("olo-session");
    let compositor = bin.join("olo-app-server");
    std::fs::copy("/bin/sh", &legacy).unwrap();
    std::fs::copy("/bin/sh", &current).unwrap();
    prepare_compositor(&compositor);
    let capture = |program: &Path, preferred: &str, inherited: &str| {
        let mut child = spawn_copied(
            olo_armada_proto::fds::command(program)
                .args(["-c", "\"$1\" 15 & child=$!; trap 'kill \"$child\"; wait \"$child\"; exit 0' TERM; wait \"$child\"", "fixture"])
                .arg(&compositor)
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("TABULA_SCREEN", preferred)
                .env("OLO_SCREEN", inherited),
        );
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        let bin = bin.canonicalize().unwrap();
        while display_server(pid, &bin).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let screen = RemoteScreenInfo { screen_id: "qa".into(), pid: Some(pid), running: true, ..Default::default() };
        let found = ScreenSession::capture(&screen, dir.path(), &bin).is_some();
        // SAFETY: this is the child spawned above, still ours until it is waited for.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let _ = child.wait();
        found
    };
    assert!(capture(&current, "other", "qa"));
    assert!(capture(&legacy, "qa", "other"), "the pinned legacy session was omitted");
}

/// No new run's sockets go in a login's runtime folder, lingering or not: not one the
/// build before handed over, nor one the daemon was given, nor one reached by a link;
/// those runs go in the state's own folder. A runtime folder that is no login's (a
/// service's) is used where it is the account's alone; a folder the last build handed
/// over there too. (The logins' folder is the test's own, in place of `/run/user`.)
#[test]
fn no_new_run_is_put_in_a_logins_folder() {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    let dir = crate::engine::tests::TestDir::make("olo-roots-", "", usize::MAX, None);
    let (logins, service, state) = (dir.join("user"), dir.join("service"), dir.join("state"));
    let login = logins.join("1002");
    for d in [&login.join("olo-armada"), &service.join("olo-armada"), &state] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
    }
    let into_login = dir.join("link");
    std::os::unix::fs::symlink(&login, &into_login).unwrap();
    let own = state.join("run");
    let root = |handed: Option<&Path>, given: &Path| agents_root_in(&state, handed, Some(given.to_path_buf()), &logins);

    assert_eq!(root(None, &login), own, "given a login's folder");
    assert_eq!(root(Some(&login.join("olo-armada")), &login), own, "handed one in a login's folder");
    assert_eq!(root(None, &into_login), own, "given a link into a login's folder");
    assert_eq!(root(None, &service), service.join("olo-armada"));
    assert_eq!(root(Some(&service.join("olo-armada")), &login), service.join("olo-armada"));
    // (A service's folder open to others: not the account's alone.)
    std::fs::set_permissions(&service, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(root(None, &service), own);
}

/// A stand-in for Olo on a host, under `home`: an `olo-screen` that keeps its screens
/// as files beside it, answers `list` as the real one does, and writes what it is
/// told to type, and how it was told, where a test can read it.
pub(crate) fn stand_in_olo(home: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = home.join(".local/share/olo/desktop/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let kept = home.join("screens-kept");
    std::fs::create_dir_all(&kept).unwrap();
    let script = format!(
        r#"#!/bin/sh
# (olo-screen type NAME --stdin and OLO_SCREENS_STATE: the words the daemon looks for.)
kept="${{OLO_SCREENS_STATE:-{kept}}}"
mkdir -p "$kept"
case "$1" in
  list)
    printf '['; sep=''
    for f in "$kept"/*.state; do
      [ -e "$f" ] || continue
      name=$(basename "$f" .state)
      printf '%s{{"name":"%s","state":"%s","width":1280,"height":800,"scale":1.0,"title":null}}' "$sep" "$name" "$(cat "$f")"; sep=','
    done
    printf ']\n';;
  start) echo running > "$kept/$2.state"; printf '{{"name":"%s"}}\n' "$2";;
  stop) [ -e "$kept/$2.state" ] || {{ echo "no screen $2" >&2; exit 1; }}; echo stopped > "$kept/$2.state";;
  run) shift; echo "$@" >> "$kept/ran";;
  type)
    echo "$@" >> "$kept/argv"
    [ "$3" = "--stdin" ] && cat > "$kept/$2.typed";;
  *) exit 2;;
esac
"#,
        kept = kept.display()
    );
    let program = bin.join("olo-screen");
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    kept
}
