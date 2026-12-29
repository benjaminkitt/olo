//! A fresh server can report a custom socket while a second listener
//! appears at a conventional name. Both listeners belong to this test.
use super::*;
use olo_rex_client::discover_or_start_local_socket;
use std::os::unix::net::UnixListener;

const EXPLICIT: &str = "startup::an_explicit_local_socket_never_launches_or_falls_back";
const TEST: &str = "startup::local_start_uses_the_reported_socket_or_refuses_an_ambiguous_report";
const OTHER: &str = "/work/run/rex/rex.sock";
const SELECTED: &str = "/work/run/rex/selected.sock";

// Publish the second socket between the initial probe and the reply.
// The first status request sees no server. A repeat would find the one
// named in the report, even on releases without JSON startup support.
const HELPER: &str = r#"#!/bin/sh
set -eu
[ -z "${DYLD_INSERT_LIBRARIES-}${__XPC_DYLD_INSERT_LIBRARIES-}" ] || exit 3
printf '%s\n' "$*" >> /work/calls
case "$*" in
    '--autostart=false server status --json')
        [ -S /work/run/rex/rex.sock ] || [ -f /work/status-ready ] || exit 1
        report=/work/status
        ;;
    'server start'|'server start --json')
        if [ "$*" = "server start --json" ] && [ -f /work/legacy ]; then
            printf '%s\n' 'Error: unknown flag: --json' >&2
            exit 1
        fi
        mv /work/pending /work/run/rex/rex.sock
        report=/work/start
        ;;
    *) exit 2 ;;
esac
while IFS= read -r data; do printf '%s\n' "$data"; done < "$report"
"#;

fn launch(dir: &Path, binary: &Path, test: &str) -> Result {
    let mut run = isolated(dir, unsafe { libc::geteuid() }, unsafe { libc::getegid() }, "fixture")?;
    run.arg("--ro-bind").arg(env::current_exe()?).arg("/suite").arg("--ro-bind").arg(binary).arg("/usr/bin/rex");
    for tool in ["sh", "mv"] {
        let path = format!("/usr/bin/{tool}");
        run.args(["--ro-bind", &path, &path]);
    }
    run.arg("--clearenv");
    if test == EXPLICIT {
        run.args(["--setenv", "REX_SERVER_SOCKET", "unix:///work/run/rex/selected.sock"]);
    } else if test == TEST {
        // These names have no loader effect on Linux. They must stay
        // on the parent when launching the helper.
        run.args(["--setenv", "DYLD_INSERT_LIBRARIES", "fixture", "--setenv", "__XPC_DYLD_INSERT_LIBRARIES", "fixture"]);
    }
    let ok = run
        .args([
            "--setenv",
            "HOME",
            HOME,
            "--setenv",
            "XDG_RUNTIME_DIR",
            "/work/run",
            "--setenv",
            "XDG_STATE_HOME",
            "/work/state",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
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
    assert!(ok.success(), "private startup selection failed");
    assert_eq!(fs::read(dir.join("passed"))?, b"ok");
    Ok(())
}

fn check_guest(expected: Option<&str>) -> Result {
    assert_eq!(env::current_exe()?, Path::new("/suite"));
    assert_eq!(env::var("HOME")?, HOME);
    assert_eq!(env::var("XDG_RUNTIME_DIR")?, "/work/run");
    assert_eq!(env::var("REX_SERVER_SOCKET").ok().as_deref(), expected);
    assert_ne!(unsafe { libc::geteuid() }, 0);
    assert_eq!(fs::read_to_string("/etc/passwd")?, fs::read_to_string("/work/etc/passwd")?);
    Ok(())
}

#[tokio::test]
#[ignore = "needs unprivileged Bubblewrap, no Rex installation or running service"]
async fn an_explicit_local_socket_never_launches_or_falls_back() -> Result {
    if env::current_exe()? != Path::new("/suite") {
        let scratch = test_dir::new("rex-chosen-");
        let helper = scratch.path().join("helper");
        fs::write(&helper, HELPER)?;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
        return launch(scratch.path(), &helper, EXPLICIT);
    }
    check_guest(Some("unix:///work/run/rex/selected.sock"))?;
    fs::create_dir("/work/run/rex")?;
    let _other = UnixListener::bind(OTHER)?;
    assert!(discover_or_start_local_socket(true).await.is_err());
    let selected = UnixListener::bind(SELECTED)?;
    assert_eq!(discover_or_start_local_socket(false).await?, Path::new(SELECTED));
    drop(selected);
    assert!(discover_or_start_local_socket(true).await.is_err());
    assert!(!Path::new("/work/calls").exists());
    fs::write("/work/passed", b"ok")?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs the four verified executables in OLO_REX_TEST_BUILDS and unprivileged Bubblewrap"]
async fn local_start_and_warm_discovery_on_private_pins() -> Result {
    const NAME: &str = "startup::local_start_and_warm_discovery_on_private_pins";
    if env::current_exe()? != Path::new("/suite") {
        let pins = PathBuf::from(env::var_os("OLO_REX_TEST_BUILDS").ok_or("Set OLO_REX_TEST_BUILDS")?);
        assert!(pins.is_absolute() && pins.canonicalize()? == pins && !pins.starts_with("/usr") && !pins.starts_with("/opt"));
        for (version, revision) in PREVIOUS.iter().map(|&(v, r, _)| (v, r)).chain([(TARGET, 75)]) {
            let bin = pins.join(version).join("rex");
            assert!(bin.symlink_metadata()?.is_file() && bin.canonicalize()? == bin);
            let scratch = test_dir::new("rex-local-");
            fs::write(scratch.path().join("expected"), format!("{version} {revision}"))?;
            launch(scratch.path(), &bin, NAME)?;
            eprintln!("PASS {version} API {revision} local start, warm discovery and idle stop");
        }
        return Ok(());
    }
    check_guest(None)?;
    assert!(discover_or_start_local_socket(false).await.is_err());
    let path = timeout(Duration::from_secs(30), discover_or_start_local_socket(true)).await??;
    assert!(path.starts_with("/work") || path.starts_with("/run/user") || path.starts_with("/tmp"));
    let (ctrl, _events) = ControlClient::connect_unix(UnixStream::connect(&path).await?, ClientIdentity::olo_rex(None)).await?;
    let status = ctrl.server_status().await?.payload;
    let version = ctrl.server_version().await?.payload;
    assert_eq!(fs::read_to_string("/work/expected")?, format!("{} {}", version.version, ctrl.api_revision()));
    assert_eq!(status.session_count, 0);
    assert!(status.pid > 1 && !status.instance_id.is_empty());
    use std::os::unix::fs::MetadataExt as _;
    let program = fs::metadata("/usr/bin/rex")?;
    let running = fs::metadata(format!("/proc/{}/exe", status.pid))?;
    assert_eq!((program.dev(), program.ino()), (running.dev(), running.ino()));
    assert_eq!(discover_or_start_local_socket(false).await?, path);
    assert_eq!(ctrl.server_status().await?.payload.instance_id, status.instance_id);
    ctrl.call_raw("server.stop", Some(json!({"if_idle":true}))).await?;
    timeout(Duration::from_secs(6), async {
        while path.exists() {
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    fs::write("/work/passed", b"ok")?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs unprivileged Bubblewrap, no Rex installation or running service"]
async fn local_start_uses_the_reported_socket_or_refuses_an_ambiguous_report() -> Result {
    if env::current_exe()? != Path::new("/suite") {
        let scratch = test_dir::new("rex-start-");
        let helper = scratch.path().join("helper");
        fs::write(&helper, HELPER)?;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
        return launch(scratch.path(), &helper, TEST);
    }
    check_guest(None)?;
    assert_eq!(fs::read_to_string("/usr/bin/rex")?, HELPER);
    fs::create_dir("/work/run/rex")?;
    fs::write("/work/state/rex.log", b"")?;
    let _selected = UnixListener::bind(SELECTED)?;
    let endpoint = format!("unix://{SELECTED}");
    let mut status = json!({
        "endpoint": endpoint, "pid": std::process::id(), "instance_id":"instance",
        "host_id":"private", "started_at":"2026-12-28T00:00:00Z", "rex_version":"1.0.1",
        "api_revision":31, "exit_empty":false, "session_count":0, "log_path":"/work/state/rex.log",
        "listeners":[{"transport":"unix","addresses":[endpoint]}]
    });
    fs::write("/work/status", format!("{status}\n"))?;
    status["started"] = true.into();
    let mut reports = vec![(format!("{status}\n"), true), (format!("{status}\n{status}\n"), false)];
    reports.push((format!("{status}{}\n", " ".repeat(256 * 1024)), false));
    reports.push((format!("{{\"started\":false,{}\n", &status.to_string()[1..]), false));
    for (key, value, valid) in [
        ("started", json!(false), true),
        ("started", json!("yes"), false),
        ("pid", json!(0), false),
        ("api_min_revision", json!(32), false),
        ("session_count", json!(-1), false),
        ("log_path", json!("relative.log"), false),
        ("endpoint", json!("unix://relative.sock"), false),
        ("endpoint", json!("unix:///work/run/rex/gone.sock"), false),
    ] {
        let mut other = status.clone();
        other[key] = value;
        reports.push((format!("{other}\n"), valid));
    }
    for (report, valid) in reports {
        let _other = UnixListener::bind("/work/pending")?;
        fs::write("/work/start", report)?;
        fs::write("/work/calls", b"")?;
        let result = timeout(Duration::from_secs(7), discover_or_start_local_socket(true)).await?;
        for name in ["DYLD_INSERT_LIBRARIES", "__XPC_DYLD_INSERT_LIBRARIES"] {
            assert_eq!(env::var(name)?, "fixture");
        }
        let calls = fs::read_to_string("/work/calls")?;
        assert_eq!(calls.lines().filter(|s| s.starts_with("server start")).count(), 1);
        if valid {
            assert_eq!(result?, Path::new(SELECTED), "the unrelated conventional socket won after startup");
        } else {
            assert!(result.is_err(), "accepted an invalid or unreachable startup report");
        }
        assert_eq!(discover_or_start_local_socket(true).await?, Path::new(OTHER));
        assert_eq!(fs::read_to_string("/work/calls")?, calls, "the warm path invoked the helper");
        fs::remove_file(OTHER)?;
    }
    let ready = Path::new("/work/status-ready");
    fs::write(ready, b"")?;
    for report in [json!({"endpoint":endpoint}), json!({"listeners":[{"transport":"unix","addresses":[SELECTED]}]}), json!({"listeners":[{"transport":"unix","endpoint":endpoint}]})] {
        fs::write("/work/status", format!("{report}\n"))?;
        fs::write("/work/calls", b"")?;
        assert_eq!(discover_or_start_local_socket(false).await?, Path::new(SELECTED));
        assert_eq!(fs::read_to_string("/work/calls")?, "--autostart=false server status --json\n");
    }
    fs::remove_file(ready)?;
    fs::write("/work/legacy", b"")?;
    let _other = UnixListener::bind("/work/pending")?;
    fs::write("/work/calls", b"")?;
    fs::write("/work/start", b"Server started\n")?;
    assert_eq!(discover_or_start_local_socket(true).await?, Path::new(SELECTED));
    assert_eq!(fs::read_to_string("/work/calls")?.lines().filter(|s| s.starts_with("server start")).collect::<Vec<_>>(), ["server start --json", "server start"]);
    fs::write("/work/passed", b"ok")?;
    Ok(())
}
