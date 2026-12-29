//! A daemon given its folders by paths not from `/`, as `--state-dir state` gives one, and
//! agents that work in another folder: every path an agent is started with opens from there.
//! (Told as the daemon was given them, an agent looked for its MCP servers, its rules and
//! `oa`'s socket in its own folder, found nothing there, and nothing said so.)

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use olo_armada_proto::integrations::{Auth, Mcp, Scope, Transport};
use olo_armada_proto::{AgentManifest, AuthLevel, CallerContext, CliKind, Request, RpcEnvelope, RpcReply, UserIdentity};

#[path = "../src/test_dir.rs"]
mod test_dir;

#[test]
fn command_arguments_reject_invalid_text_without_a_panic_or_lossy_echo() {
    use std::ffi::OsStr;
    use std::os::unix::{ffi::OsStrExt as _, process::CommandExt as _};
    let dir = test_dir::TestDir::new("oa-args");
    for binary in [env!("CARGO_BIN_EXE_oa"), env!("CARGO_BIN_EXE_olo-armadad")] {
        let run = |bad: bool| {
            let mut cmd = Command::new(binary);
            cmd.current_dir(&*dir)
                .env_clear()
                .env("HOME", &*dir)
                .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
                .env("OLO_ARMADA_SOCK", dir.join("unused.sock"))
                .arg0(OsStr::from_bytes(b"/private/\xff/oa"))
                .arg("--version");
            if bad {
                cmd.arg(OsStr::from_bytes(b"private-token-\xfe"));
            }
            cmd.output().unwrap()
        };
        let bad = run(true);
        assert_eq!(bad.status.code(), Some(2), "{binary} refused an invalid argument");
        let why = String::from_utf8(bad.stderr).unwrap();
        assert!(why.contains("UTF-8") && !why.contains("private-token"), "{why}");
        let valid = run(false);
        assert!(valid.status.success() && valid.stdout.starts_with(b"oa / olo-armadad"));
    }
}

/// The daemon, ended with its test.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
    let by = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < by, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn daemon_jobs_and_agent_jobs_keep_non_utf8_program_and_state_folders() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    let dir = test_dir::TestDir::new("job-env");
    let [state, home, work, runtime] = ["state", "home", "work", "rt"].map(|name| dir.join(name));
    let bin = dir.join(OsStr::from_bytes(b"bin-\xfe"));
    let xdg = dir.join(OsStr::from_bytes(b"state-\xff"));
    for folder in [&bin, &xdg, &home, &work, &state, &runtime] {
        std::fs::DirBuilder::new().mode(0o700).create(folder).unwrap();
    }
    let script = bin.join("show-job-env");
    std::fs::write(
        &script,
        r#"#!/bin/sh
printf '%s\0%s\0' "$PATH" "$XDG_STATE_HOME" > "$1.tmp" && mv "$1.tmp" "$1"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .arg("daemon")
            .current_dir(&*dir)
            .env_clear()
            .env("HOME", &home)
            .env("USER", "olo-test")
            .env("OLO_ARMADA_STATE_DIR", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_STATE_HOME", &xdg)
            .env("PATH", std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    let sock = state.join("armadad.sock");
    until("the test daemon never opened its own socket", || sock.exists().then_some(()));
    let done = |request| {
        let reply = olo_armadad::server::unix_rpc(&sock, &RpcEnvelope { id: 1, caller: CallerContext::operator(), request }).unwrap();
        assert!(reply.ok, "{:?}", reply.error);
    };
    let cwd = work.to_str().unwrap();
    done(Request::ProjectCreate { name: "t".into(), root_cwd: cwd.into(), make_folder: false, accent: None });
    done(Request::JobRun {
        tree_id: "t".into(),
        name: "check".into(),
        command: vec!["show-job-env".into(), "person".into()],
        cwd: cwd.into(),
        lock_name: None,
        slot_name: None,
        output_path: None,
        retry_on_capacity: false,
        quiet: true,
        no_tty: true,
    });
    let mut agent = AgentManifest::minimal("t", "check", CliKind::Command, cwd);
    agent.policy.allow_token_pool = false;
    agent.flags = vec!["/bin/sh".into(), "-c".into(), r#"show-job-env agent && "$1" job run t check --no-tty -- show-job-env job"#.into(), "sh".into(), env!("CARGO_BIN_EXE_oa").into()];
    done(Request::AgentUpsert { manifest: agent, start_now: true });
    for name in ["person", "agent", "job"] {
        let data = until(&format!("{name} never ran"), || std::fs::read(work.join(name)).ok());
        let mut values = data.split(|b| *b == 0);
        assert!(values.next().unwrap().split(|b| *b == b':').any(|entry| entry == bin.as_os_str().as_bytes()), "{name} lost its program folder");
        assert_eq!(values.next().unwrap(), xdg.as_os_str().as_bytes(), "{name} lost its state folder");
    }
}

#[test]
fn an_agent_in_another_folder_can_open_every_path_it_is_given() {
    // (Runs are made in the runtime folder where only the account can enter it, else in the
    // state folder.)
    for (runtime, runs) in [(0o700, "rt/olo-armada/r"), (0o755, "state/run/r")] {
        let dir = test_dir::TestDir::new("whole");
        let (home, work) = (dir.join("home"), dir.join("work"));
        let bin = home.join(".local/bin");
        for folder in [&dir.join("state"), &bin, &work] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder).unwrap();
        }
        std::fs::create_dir(dir.join("rt")).unwrap();
        std::fs::set_permissions(dir.join("rt"), std::fs::Permissions::from_mode(runtime)).unwrap();
        for name in ["agy", "pi"] {
            // (In its working folder, each argument and variable ended by a NUL: a path may
            // hold a space or a line break.)
            let program = bin.join(name);
            let script = "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 1.10.0; exit; fi\nprintf '%s\\0' \"$@\" > NAME.argv\nenv -0 > NAME.part\nmv NAME.part NAME.env\nexec sleep 600\n";
            std::fs::write(&program, script.replace("NAME", name)).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _daemon = Daemon(
            Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
                .arg("daemon")
                .current_dir(&*dir)
                .env_clear()
                .envs([("PATH", "/usr/bin:/bin"), ("USER", "olo-test"), ("OLO_ARMADA_STATE_DIR", "state"), ("XDG_RUNTIME_DIR", "rt")])
                .env("HOME", &home)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap())
                .spawn()
                .unwrap(),
        );
        let ask = |request: Request| -> Option<RpcReply> {
            // SAFETY: getuid has no preconditions.
            let user = UserIdentity { handle: "olo-test".into(), email: String::new(), display_name: "olo-test".into(), auth_level: AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } } };
            olo_armadad::server::unix_rpc(&dir.join("state/armadad.sock"), &RpcEnvelope { id: 1, caller: CallerContext { user: Some(user), ..Default::default() }, request }).ok()
        };
        let done = |request: Request| {
            let reply = ask(request).expect("the daemon answers");
            assert!(reply.ok, "{:?}", reply.error);
        };
        until("the daemon never answered", || ask(Request::DaemonStatus).filter(|r| r.ok));
        done(Request::ProjectCreate { name: "t".into(), root_cwd: work.to_string_lossy().into_owned(), make_folder: false, accent: None });
        let change = Mcp::Add { name: "docs".into(), transport: Transport::Http { url: "https://docs.example/mcp".into(), auth: Auth::None }, harnesses: vec![CliKind::Antigravity, CliKind::Pi] };
        done(Request::Mcp { tree_id: "t".into(), scope: Scope::Project, change });

        for (name, cli, flags) in [("agy", CliKind::Antigravity, &["--add-dir", "--add-dir", "--settings"][..]), ("pi", CliKind::Pi, &["--extension"])] {
            let mut agent = AgentManifest::minimal("t", name, cli, work.to_string_lossy());
            agent.policy.allow_token_pool = false;
            done(Request::AgentUpsert { manifest: agent, start_now: true });
            let env = until(&format!("{name} never started"), || std::fs::read_to_string(work.join(format!("{name}.env"))).ok());
            let argv: Vec<String> = std::fs::read_to_string(work.join(format!("{name}.argv"))).unwrap().split_terminator('\0').map(str::to_owned).collect();
            let mut given: Vec<(String, String)> = argv.windows(2).filter(|pair| flags.contains(&pair[0].as_str())).map(|pair| (pair[0].clone(), pair[1].clone())).collect();
            assert_eq!(given.iter().map(|(flag, _)| flag.as_str()).collect::<Vec<_>>(), flags, "{argv:?}");
            for name in ["OLO_ARMADA_SOCK", "SSH_AUTH_SOCK", "XDG_RUNTIME_DIR", "TMPDIR"] {
                let value = env.split_terminator('\0').find_map(|set| set.strip_prefix(name)?.strip_prefix('=')).unwrap_or_else(|| panic!("no {name}"));
                given.push((name.into(), value.into()));
            }
            let run = dir.join(runs);
            assert!(given.iter().any(|(name, path)| name == "XDG_RUNTIME_DIR" && Path::new(path).file_name().is_some_and(|name| run.join(name).is_dir())), "{given:?}");
            // (From its own folder, as it opens them.)
            let lost: Vec<_> = given.iter().filter(|(_, path)| !work.join(path).exists()).collect();
            assert!(lost.is_empty(), "{name} can't open {lost:?}");
            if let Some((_, settings)) = given.iter().find(|(flag, _)| flag == "--settings") {
                let settings: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(settings).unwrap()).unwrap();
                assert_eq!(settings["trustedWorkspaces"], serde_json::json!([work, given[1].1]));
            }
        }
    }
}
