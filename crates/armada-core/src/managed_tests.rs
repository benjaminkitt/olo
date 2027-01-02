use super::*;
use std::{os::unix::net::UnixListener, process::Stdio, time::Duration};

const HANG_GUARD: Duration = Duration::from_secs(75);

fn private(name: &str) -> Option<PathBuf> {
    private_child(name, false)
}

/// What a test started by [`private_unreadable`] prints as it ends.
fn ran_unreadable(name: &str) -> String {
    format!("{name}: ran where no other process reads this one")
}

/// [`private`], and in the child no other process can read this one, its own children
/// among them, as none can read `olo-armadad` (`PR_SET_DUMPABLE` 0). The flag is the whole
/// process's, so the child sets it only once it has checked that it is the process this
/// test started and runs this one test alone. The test prints [`ran_unreadable`] as it ends.
fn private_unreadable(name: &str) -> Option<PathBuf> {
    private_child(name, true)
}

fn private_child(name: &str, unreadable: bool) -> Option<PathBuf> {
    let test = format!("pool::managed::tests::{name}");
    let alone = ["--ignored", "--exact", &test, "--test-threads=1", "--nocapture"];
    if let Some(root) = std::env::var_os("MANAGED_TEST_ROOT") {
        let root = PathBuf::from(root);
        assert_eq!(root, std::env::temp_dir());
        if unreadable {
            // SAFETY: getppid has no preconditions.
            assert_eq!(std::env::var("MANAGED_TEST_PARENT").ok(), Some(unsafe { libc::getppid() }.to_string()), "not the process this test started");
            assert_eq!(std::env::args().skip(1).collect::<Vec<_>>(), alone, "not this one test alone");
            // SAFETY: prctl with integers, in a process that runs this test alone.
            assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
        }
        return Some(root);
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = olo_armada_proto::fds::command(std::env::current_exe().unwrap())
        .args(if unreadable { &alone[..] } else { &alone[..3] })
        .env_clear()
        .env("MANAGED_TEST_PARENT", std::process::id().to_string())
        .env("TMPDIR", root).env("MANAGED_TEST_ROOT", root)
        .env("HOME", root.join("home")).env("CODEX_HOME", root.join("home/codex")).env("CLAUDE_CONFIG_DIR", root.join("home/claude"))
        .env("OLO_ARMADA_STATE_DIR", root.join("state")).env("OLO_ARMADA_SOCK", root.join("daemon"))
        .env("XDG_RUNTIME_DIR", root.join("run")).env("PATH", "/bin")
        .env("OPENAI_API_KEY", "fictional").env("HTTPS_PROXY", format!("http://{}", proxy.local_addr().unwrap()))
        .stdout(Stdio::piped()).spawn().unwrap();
    let guard = std::time::Instant::now() + HANG_GUARD;
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= guard {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name} exceeded the 75 s hang guard");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let result = child.wait_with_output().unwrap();
    let log = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success() && log.contains("1 passed"), "{name} did not pass in the child: {log}");
    assert!(!unreadable || log.contains(&ran_unreadable(name)), "{name} did not run to its end in the child: {log}");
    None
}

fn config(dir: &Path) -> PtySpawnConfig {
    PtySpawnConfig {
        argv: vec!["/bin/sh".into(), "stand-in".into(), "--no-daemon".into()],
        cwd: dir.into(),
        cols: 80,
        rows: 24,
        env: [("HOME".into(), dir.join("home").into()), ("OLO_ARMADA_SOCK".into(), dir.join("daemon").into()), ("PROJECT".into(), "Studio".into())].into(),
        env_strip: vec![],
        allow_token_pool: true,
        init: None,
        supervise: None,
        run: 1,
        personal: false,
        inherit: Inherit::Allowlisted,
        job: None,
        gate: None,
    }
}

#[test]
fn managed_programs_withdraw_only_their_own_otalk_skill() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    for cli in super::super::PROGRAMS {
        let root = dir.path().join(cli.as_str());
        let path = skill_folder(cli, &root).join("otalk/SKILL.md");
        let prepare = |carried: &[skills::Skill]| {
            let mut store = Store::of(&home, "/studio", &Default::default(), dir.path());
            configure(cli, &root, &mut config(dir.path()), &mut store, carried, None).unwrap();
        };
        prepare(&[skills::ARMADA, skills::OTALK]);
        assert_eq!(fs::read_to_string(&path).unwrap(), skills::OTALK.text);
        prepare(&[skills::ARMADA]);
        assert!(!path.exists());
        fs::write(&path, "Personal").unwrap();
        prepare(&[skills::ARMADA]);
        assert_eq!(fs::read_to_string(path).unwrap(), "Personal");
    }
}

#[test]
#[ignore = "live: three stand-in programs with private settings, skills and transcripts"]
fn each_program_uses_its_own_root_without_resuming() {
    let Some(dir) = private("each_program_uses_its_own_root_without_resuming") else { return };
    fs::write(dir.join("stand-in"), r#"set -eu
test "$PROJECT" = Studio
test "$OLO_ARMADA_SOCK" = "$PWD/daemon"
test -z "${HTTPS_PROXY:-}${OPENAI_API_KEY:-}"
case "$KIND" in
    claude) root=$CLAUDE_CONFIG_DIR ;;
    codex) root=$CODEX_HOME
        test "$1" = --no-daemon
        test "$2" = -c
        test "$3" = 'cli_auth_credentials_store="file"' ;;
    agy) root=$HOME
        test "$OLO_ARMADA_QUOTA_BUCKET" = studio
        test "$DBUS_SESSION_BUS_ADDRESS" = unix:path=/dev/null
        test -f "$root/.agents/skills/olo-agent-armada/SKILL.md" ;;
esac
test "$root" = "$PWD/$KIND"
if test "$KIND" != agy; then test -f "$root/skills/olo-agent-armada/SKILL.md"; fi
"#).unwrap();
    let home = dir.join("home");
    let old = Store::of(&home, "/studio", &Default::default(), &dir);
    for cli in super::super::PROGRAMS {
        let mut store = old.clone();
        let root = dir.join(cli.as_str());
        let mut cfg = config(&dir);
        cfg.env.insert("KIND".into(), cli.as_str().into());
        cfg.env.insert("OLO_ARMADA_QUOTA_BUCKET".into(), "other".into());
        configure(cli, &root, &mut cfg, &mut store, &[skills::ARMADA], Some("studio")).unwrap();
        if cli != CliKind::Antigravity {
            assert!(!cfg.env.contains_key(OsStr::new("OLO_ARMADA_QUOTA_BUCKET")));
        }
        let child = olo_armada_pty::SpawnedPty::spawn(&cfg).unwrap();
        let mut status = 0;
        // SAFETY: this test owns the child and status is writable.
        assert_eq!(unsafe { libc::waitpid(child.pid, &mut status, 0) }, child.pid);
        assert_eq!(status, 0, "{cli:?} received the wrong environment or arguments");
        let record = match cli {
            CliKind::Claude => root.join("projects/-studio/sam.jsonl"),
            CliKind::Codex => root.join("sessions/rollout-2026-12-14T09-00-00-sam.jsonl"),
            CliKind::Antigravity => root.join(".gemini/antigravity-cli/conversations/sam.db"),
            _ => unreachable!(),
        };
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, r#"{"type":"session_meta","payload":{"id":"sam","cwd":"/studio"}}"#).unwrap();
        let probe = |store| crate::harness::probe_conversation(cli, store, "/studio", "sam").transcript_path;
        assert_eq!(probe(&store), Some(record));
        assert_eq!(probe(&old), None);
        for key in ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "HTTPS_PROXY", "ANTHROPIC_AUTH_TOKEN", "GOOGLE_APPLICATION_CREDENTIALS"] {
            let mut changed = config(&dir);
            changed.env.insert(key.into(), "fictional".into());
            assert_eq!(configure(cli, &root, &mut changed, &mut store, &[], None), Err(Override));
        }
        for flag in ["resume", "fork", "-prompt", "--resume", "-r", "--remote=other", "--profile=other", "--config=forced_chatgpt_workspace_id=other"] {
            let mut changed = config(&dir);
            changed.argv.push(flag.into());
            assert_eq!(configure(cli, &root, &mut changed, &mut store, &[], None), Err(Override));
        }
    }
}

#[test]
#[ignore = "live: a private writer waits on its own stand-in and wakes on exit"]
fn a_personal_writer_can_finish_before_the_last_save() {
    let Some(dir) = private("a_personal_writer_can_finish_before_the_last_save") else { return };
    let home = dir.join("home");
    let selection = Selection { cli: CliKind::Codex, generation: 7, id: "0000000000000001", operation: "0000000000000002" };
    let addr = dir.join("pool");
    let listener = UnixListener::bind(&addr).unwrap();
    let pool = PoolAt::Named(addr);
    let root = selection.root(&pool, &home).unwrap();
    fs::create_dir_all(&root).unwrap();
    let config_file = root.join("config.toml");
    let original = "[tui]\nstatus_line = ['model']\n";
    fs::write(&config_file, original).unwrap();
    let path = root.join("auth.json");
    fs::write(&path, "start").unwrap();
    let (seen, observe) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut line = String::new();
        BufReader::new(&socket).read_line(&mut line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["do"], "manage");
        assert_eq!(request["run"]["generation"], 7);
        assert!(!line.contains("auth.json") && !line.contains("home"));
        let mut replaced = false;
        let mut wrote = false;
        loop {
            writeln!(socket, r#"{{"managed":"ok"}}"#).unwrap();
            let mut command = [0];
            socket.read_exact(&mut command).unwrap();
            let observed = fs::read(&path).unwrap();
            if command[0] == b'F' {
                writeln!(socket, r#"{{"managed":"ok"}}"#).unwrap();
                return observed == b"last";
            }
            if !wrote && observed == b"written" {
                seen.send("write").unwrap();
                wrote = true;
            }
            if !replaced && observed == b"replaced" {
                seen.send("rename").unwrap();
                replaced = true;
            }
        }
    });
    let launch = Launch { selection, pool: &pool, home: &home, carried: &[], workspace: None, bucket: None };
    let mut cfg = config(&dir);
    cfg.init = Some(dir.join("oa"));
    let mut store = Store::of(&home, "/studio", &Default::default(), &dir);
    let (tx, rx) = mpsc::channel();
    let (ids, pids) = mpsc::channel();
    let mut active = olo_armada_proto::fds::command("/bin/sh").args(["-c", "echo ready; read line"])
        .env("CODEX_HOME", &root).stdout(Stdio::piped()).stdin(Stdio::piped()).spawn().unwrap();
    let mut ready = String::new();
    BufReader::new(active.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    assert_eq!(ready, "ready\n");
    ids.send(vec![active.id() as i32]).unwrap();
    let release = ids.clone();
    let held = config_file.clone();
    let before = thread::spawn(move || {
        assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), Waiting);
        let during = fs::read_to_string(held).unwrap();
        writeln!(active.stdin.take().unwrap(), "end").unwrap();
        assert!(active.wait().unwrap().success());
        release.send(vec![]).unwrap();
        (rx, during)
    });
    let install = |root: &Path, program: &Path| settings::edit(CliKind::Codex, root, Some(program));
    let session = launch.prepare_with(&mut cfg, &mut store, Cancel::new().unwrap(), move |s| tx.send(s).unwrap(), install, move || pids.recv_timeout(HANG_GUARD).map_err(|_| Uncertain)).unwrap();
    let (rx, during) = before.join().unwrap();
    assert!(fs::read_to_string(config_file).unwrap().contains("five-hour-limit"));
    let next = || rx.recv_timeout(HANG_GUARD).expect("no writer event");
    assert_eq!(next(), State::Reconciled);
    assert_eq!(next(), Saved);
    fs::write(root.join("auth.json"), "written").unwrap();
    assert_eq!(observe.recv_timeout(HANG_GUARD).unwrap(), "write");
    fs::write(dir.join("replacement"), "replaced").unwrap();
    fs::rename(dir.join("replacement"), root.join("auth.json")).unwrap();
    assert_eq!(observe.recv_timeout(HANG_GUARD).unwrap(), "rename");
    let terminal = |folder: &Path| olo_armada_proto::fds::command("/bin/sh").args(["-c", "read line && printf last > \"$CODEX_HOME/auth.json\""])
        .env("CODEX_HOME", folder).env("OTHER_CODEX_HOME", &root).stdin(Stdio::piped()).spawn().unwrap();
    let mut unrelated = terminal(&home);
    let mut writer = terminal(&root);
    ids.send(vec![unrelated.id() as i32, writer.id() as i32]).unwrap();
    let done = thread::spawn(move || session.finish(Left::Nothing));
    let waiting = loop {
        match rx.recv_timeout(HANG_GUARD) {
            Ok(Saved) => continue,
            event => break event.ok(),
        }
    };
    writeln!(writer.stdin.take().unwrap(), "end").unwrap();
    assert!(writer.wait().unwrap().success());
    let _ = ids.send(vec![unrelated.id() as i32]);
    let result = done.join().unwrap();
    assert!(unrelated.try_wait().unwrap().is_none());
    drop(unrelated.stdin.take());
    unrelated.wait().unwrap();
    assert!(peer.join().unwrap(), "the change ran before the writer finished");
    assert_eq!(during, original, "changed the settings of a live run");
    assert_eq!(waiting, Some(Waiting));
    assert_eq!(result, Ok(()));
}

#[test]
#[ignore = "live: a private Antigravity writer and agy 1.6's two sign-in files"]
fn an_agy_run_saves_a_sign_in_in_either_of_its_files() {
    let Some(dir) = private("an_agy_run_saves_a_sign_in_in_either_of_its_files") else { return };
    // (Each change in a session of its own, the only one after its first save.
    // The unified file is there before, and agy writes it in place.)
    for (case, expected) in [("unified", (true, false)), ("marker", (false, true))] {
        let dir = dir.join(case);
        let home = dir.join("home");
        let selection = Selection { cli: CliKind::Antigravity, generation: 7, id: "0000000000000001", operation: "0000000000000002" };
        let addr = dir.join("pool");
        fs::create_dir_all(&dir).unwrap();
        let listener = UnixListener::bind(&addr).unwrap();
        let pool = PoolAt::Named(addr);
        let root = selection.root(&pool, &home).unwrap();
        let gemini = root.join(".gemini");
        fs::create_dir_all(gemini.join("antigravity-cli")).unwrap();
        let (unified, marker) = (gemini.join("antigravity-cli/antigravity-oauth-token-unified"), gemini.join("antigravity-unified-session"));
        for file in ["antigravity-oauth-token", "antigravity-oauth-token-unified"] {
            fs::write(gemini.join("antigravity-cli").join(file), "start").unwrap();
        }
        // (What the folder held at each save the pool is asked for.)
        let (seen, observe) = mpsc::channel();
        let watched = (unified.clone(), marker.clone());
        let peer = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(HANG_GUARD)).unwrap();
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&line).unwrap()["do"], "manage");
            loop {
                writeln!(socket, r#"{{"managed":"ok"}}"#).unwrap();
                let mut command = [0];
                socket.read_exact(&mut command).unwrap();
                if command[0] == b'F' {
                    writeln!(socket, r#"{{"managed":"ok"}}"#).unwrap();
                    return;
                }
                seen.send((fs::read(&watched.0).unwrap() == b"renewed", watched.1.exists())).unwrap();
            }
        });
        let launch = Launch { selection, pool: &pool, home: &home, carried: &[], workspace: None, bucket: None };
        let mut cfg = config(&dir);
        cfg.init = Some(dir.join("oa"));
        let mut store = Store::of(&home, "/studio", &Default::default(), &dir);
        let (tx, rx) = mpsc::channel();
        let install = |root: &Path, program: &Path| settings::edit(CliKind::Antigravity, root, Some(program));
        let session = launch.prepare_with(&mut cfg, &mut store, Cancel::new().unwrap(), move |s| tx.send(s).unwrap(), install, || Ok(vec![])).unwrap();
        let next = || rx.recv_timeout(HANG_GUARD).expect("no writer event");
        assert_eq!(next(), State::Reconciled);
        assert_eq!(next(), Saved);
        assert_eq!(observe.recv_timeout(HANG_GUARD).unwrap(), (false, false));
        if case == "unified" {
            let mut file = fs::OpenOptions::new().write(true).truncate(true).open(&unified).unwrap();
            file.write_all(b"renewed").unwrap();
        } else {
            fs::write(&marker, "").unwrap();
        }
        assert_eq!(next(), Saved, "no save after the {case} changed");
        assert_eq!(observe.recv_timeout(HANG_GUARD).unwrap(), expected);
        assert_eq!(session.finish(Left::Nothing), Ok(()));
        peer.join().unwrap();
    }
}

#[test]
#[ignore = "live: losing the daemon session leaves recovery to the next daemon"]
fn disconnect_is_not_a_successful_final_save() {
    let Some(dir) = private("disconnect_is_not_a_successful_final_save") else { return };
    let home = dir.join("home");
    let socket = dir.join("pool");
    let listener = UnixListener::bind(&socket).unwrap();
    let pool = PoolAt::Named(socket);
    let selection = Selection { cli: CliKind::Claude, generation: 1, id: "0000000000000001", operation: "0000000000000002" };
    fs::create_dir_all(selection.root(&pool, &home).unwrap()).unwrap();
    let peer = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(HANG_GUARD)).unwrap();
        BufReader::new(&socket).read_line(&mut String::new()).unwrap();
        loop {
            writeln!(socket, r#"{{"managed":"ok"}}"#).unwrap();
            let mut command = [0];
            if socket.read(&mut command).unwrap() == 0 {
                break;
            }
            assert_ne!(command, [b'F'], "a lost session released a writer");
        }
    });
    let mut cfg = config(&dir);
    cfg.init = Some(dir.join("oa"));
    let mut store = Store::of(&home, "/studio", &Default::default(), &dir);
    let launch = Launch { selection, pool: &pool, home: &home, carried: &[], workspace: None, bucket: None };
    let install = |root: &Path, program: &Path| settings::edit(CliKind::Claude, root, Some(program));
    let session = launch.prepare_with(&mut cfg, &mut store, Cancel::new().unwrap(), |_| {}, install, || Ok(Vec::new())).unwrap();
    drop(session);
    peer.join().unwrap();
}

#[test]
#[ignore = "live: managed settings only, in a private home"]
fn status_first_preserves_settings_across_upgrade_and_undo() {
    let Some(dir) = private("status_first_preserves_settings_across_upgrade_and_undo") else { return };
    let root = dir.join("managed");
    let agy = root.join(".gemini/antigravity-cli");
    fs::create_dir_all(&agy).unwrap();
    let daemon = dir.join("Sam's daemon");
    let install = |cli| settings::edit(cli, &root, Some(&daemon)).unwrap();
    let file = root.join("config.toml");
    install(CliKind::Codex);
    assert!(!file.exists());
    let old = "# studio\n[tui]\nstatus_line = ['model','weekly-limit','git-branch','weekly-limit'] # sam\n";
    fs::write(&file, old).unwrap();
    install(CliKind::Codex);
    let read = || fs::read_to_string(&file).unwrap();
    let items = || read().parse::<toml::Table>().unwrap()["tui"]["status_line"].clone();
    let value = |list: &[&str]| toml::Value::try_from(list).unwrap();
    assert_eq!(items(), value(&["five-hour-limit", "weekly-limit", "model", "git-branch"]));
    assert!(read().starts_with("# studio\n") && read().ends_with("# sam\n"));
    let inode = fs::metadata(&file).unwrap().ino();
    install(CliKind::Codex);
    assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
    settings::edit(CliKind::Codex, &root, None).unwrap();
    assert_eq!(items(), value(&["model", "weekly-limit", "git-branch", "weekly-limit"]));

    for (cli, folder) in [(CliKind::Claude, &root), (CliKind::Antigravity, &agy)] {
        let path = folder.join("settings.json");
        let mut original = json!({"statusLine":{"command":"studio","padding":2}, "other":"sam"});
        if cli == CliKind::Antigravity {
            original["statusLine"]["type"] = json!("kept");
            original["usageIndicators"] = json!(["quota","context","reset"]);
            original["trustedWorkspaces"] = json!(["/studio"]);
        }
        fs::write(&path, original.to_string()).unwrap();
        let read = || serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
        install(cli);
        use crate::engine::status::{Trusted, approved};
        let (stream, _other) = UnixStream::pair().unwrap();
        let peer = crate::endpoints::peer_pidfd(&stream).unwrap();
        let consent = Trusted::new(&root, "studio");
        assert_eq!(approved(&peer, cli, &root, &consent.0).as_deref(), Some("studio"));
        assert!(approved(&peer, cli, &root, &Trusted::new(&root, "ana").0).is_none());
        assert!(approved(&peer, cli, &root, &Trusted::new(&dir, "studio").0).is_none());
        if cli == CliKind::Claude {
            use std::os::fd::AsRawFd as _;
            let mut child = olo_armada_proto::fds::command("/bin/true").env_clear().spawn().unwrap();
            let stopped = olo_armada_proto::Asker(Arc::new(process(child.id() as i32).unwrap()));
            let mut watched = libc::pollfd { fd: stopped.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: the descriptor and the one pollfd are ours. Leave
            // the exit status pending until the approval check finishes.
            let ready = unsafe { libc::poll(&mut watched, 1, 5_000) };
            let accepted = approved(&stopped, cli, &root, &consent.0);
            if ready != 1 {
                let _ = child.kill();
            }
            child.wait().unwrap();
            assert_eq!(ready, 1);
            assert!(accepted.is_none(), "a daemon that had exited approved a command");
        }
        let first = read();
        settings::verify(cli, &root, &daemon).unwrap();
        let line = &first["statusLine"];
        assert_eq!(line["padding"], 2);
        assert_eq!(line["type"], if cli == CliKind::Claude { "command" } else { "kept" });
        assert!(line["command"].as_str().unwrap().contains("hook quota-v1"));
        if cli == CliKind::Antigravity {
            assert_eq!(first["usageIndicators"], json!(["context"]));
            assert_eq!(first["trustedWorkspaces"], original["trustedWorkspaces"]);
        }
        settings::edit(cli, &root, Some(&dir.join("new"))).unwrap();
        let mut updated = read();
        assert_ne!(updated["statusLine"]["command"], line["command"]);
        updated["other"] = json!("ana");
        fs::write(&path, updated.to_string()).unwrap();
        settings::edit(cli, &root, None).unwrap();
        original["other"] = json!("ana");
        assert_eq!(read(), original);
        install(cli);
        let mut edited = read();
        edited["statusLine"]["command"] = json!("kim");
        fs::write(&path, edited.to_string()).unwrap();
        assert_eq!(settings::verify(cli, &root, &daemon), Err(State::SettingsChanged));
        assert_eq!(settings::edit(cli, &root, Some(&daemon)), Err(State::SettingsChanged));
        settings::edit(cli, &root, None).unwrap();
        assert_eq!(read()["statusLine"]["command"], "kim");
    }
}

#[test]
#[ignore = "live: unsafe files and overrides in a private home"]
fn a_settings_override_cannot_replace_the_status_helper() {
    let Some(dir) = private("a_settings_override_cannot_replace_the_status_helper") else { return };
    let root = dir.join("managed");
    fs::create_dir(&root).unwrap();
    let path = root.join("settings.json");
    let other = dir.join("other");
    fs::write(&other, "{}").unwrap();
    let edit = || settings::edit(CliKind::Claude, &root, Some(&dir.join("oa")));
    std::os::unix::fs::symlink(&other, &path).unwrap();
    assert!(edit().is_err());
    fs::remove_file(&path).unwrap();
    fs::hard_link(&other, &path).unwrap();
    assert!(edit().is_err());
    assert_eq!(fs::read_to_string(other).unwrap(), "{}");
    let args = |raw: &[&str]| raw.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    for flags in [&["claude","--settings","project"][..], &["claude",r#"--settings={"statusLine":{"command":"kim"}}"#],
                  &["claude","--settings={}","--settings={}"]] {
        assert!(settings::check(CliKind::Claude, &args(flags), None).is_err());
    }
    assert!(settings::check(CliKind::Codex, &args(&["codex","-c",r#""tui".status_line=[]"#]), None).is_err());
    let (flags, _, _) = crate::engine::hooks::claude_flags_with_hooks(&[], "fictional", true);
    let mut argv = args(&["claude"]);
    argv.extend(flags);
    settings::check(CliKind::Claude, &argv, None).unwrap();
    let argv = args(&["agy","--settings","workspace"]);
    assert!(settings::check(CliKind::Antigravity, &argv, None).is_err());
    settings::check(CliKind::Antigravity, &argv, Some(Path::new("workspace"))).unwrap();
}

#[test]
#[ignore = "live: retry a failed settings write in a private home"]
fn a_failed_write_keeps_the_original_until_recovery() {
    let Some(dir) = private("a_failed_write_keeps_the_original_until_recovery") else { return };
    let root = dir.join("managed");
    fs::create_dir(&root).unwrap();
    let file = root.join("settings.json");
    let edit = || settings::edit(CliKind::Claude, &root, Some(&dir.join("oa")));
    let large = json!({"other":"x".repeat((256 << 10)-32)}).to_string();
    fs::write(&file, &large).unwrap();
    assert!(edit().is_err());
    assert!(fs::read_to_string(&file).unwrap() == large);
    // A person edited the affected key after the receipt, before a retry.
    fs::write(&file, r#"{"statusLine":{"command":"ana"}}"#).unwrap();
    assert_eq!(edit(), Err(State::SettingsChanged));
    fs::write(&file, r#"{"other":"sam"}"#).unwrap();
    edit().unwrap();
    settings::edit(CliKind::Claude, &root, None).unwrap();
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&fs::read(file).unwrap()).unwrap(), json!({"other":"sam"}));
}

use crate::engine::check::{Checks, Demand, Failure, Target, Trigger};

fn target() -> Target {
    Target {
        program: CliKind::Antigravity, paused: false, generation: 3, account: "0000000000000006".into(), sign_in: 1, buckets: vec!["studio".into()],
    }
}

fn check_program(dir: &Path, script: &str) -> PathBuf {
    let bin = dir.join("agy");
    let start = r#"#!/usr/bin/python3 -I
import os, sys, socket
from pathlib import Path
assert sys.argv[1:] == ["usage", "--json"]
assert os.getcwd() == os.environ["HOME"]
assert os.environ["TMPDIR"] == os.getcwd() + "/tmp"
assert os.environ["DBUS_SESSION_BUS_ADDRESS"] == "unix:path=/dev/null"
assert not {"OLO_ARMADA_SOCK", "OPENAI_API_KEY", "HTTPS_PROXY", "CLAUDE_CONFIG_DIR", "CODEX_HOME"} & os.environ.keys()
"#;
    fs::write(dir.join("worker.py"), format!("{start}{script}\n")).unwrap();
    install_program(&bin, b"1.5.30\n");
    bin
}

/// A stand-in that answers `--version` with these bytes.
fn install_program(bin: &Path, version: &[u8]) {
    // agy 1.6.1 holds its version after `CORE`, and `LINUX` beside
    // other strings: nothing in the file says which bytes to trust.
    install_stand_in(bin, &format!("sys.stdout.buffer.write(bytes({version:?}))"), &[b"\0LINUX\0amd64\0CORE\0", version].concat());
}

/// `path` as one word of a shell script, byte for byte: a scratch folder's name may hold
/// an apostrophe or bytes that are no UTF-8.
fn sh_quoted(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut word = vec![b'\''];
    for &byte in path.as_os_str().as_bytes() {
        if byte == b'\'' { word.extend_from_slice(b"'\\''") } else { word.push(byte) }
    }
    word.push(b'\'');
    word
}

/// A stand-in agy. Asked `--version` it runs `asked` (Python) in the
/// home it was given, which must be new, empty and the account's
/// alone; any other arguments go to `worker.py`. `tail` ends the file.
fn install_stand_in(bin: &Path, asked: &str, tail: &[u8]) {
    use std::os::unix::fs::PermissionsExt as _;
    let (worker, version) = (bin.with_file_name("worker.py"), bin.with_file_name("version.py"));
    let start = r#"import os, signal, stat, subprocess, sys
from pathlib import Path
home = os.environ["HOME"]
assert sys.argv[1:] == ["--version"]
assert os.getcwd() == home and os.listdir(home) == [] and stat.S_IMODE(os.stat(home).st_mode) == 0o700
assert os.environ["TMPDIR"] == home + "/tmp"
assert os.environ["DBUS_SESSION_BUS_ADDRESS"] == "unix:path=/dev/null"
assert not {"OLO_ARMADA_SOCK", "OPENAI_API_KEY", "HTTPS_PROXY", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "MANAGED_TEST_ROOT"} & os.environ.keys()
assert sys.stdin.read() == ""
"#;
    fs::write(&version, format!("{start}{asked}\n")).unwrap();
    let mut bytes =
        [b"#!/bin/sh\n[ \"$1\" = --version ] && exec /usr/bin/python3 -I ".as_slice(), &sh_quoted(&version), b" \"$@\"\nexec /usr/bin/python3 -I ", &sh_quoted(&worker), b" \"$@\"\nexit 1\n#"]
            .concat();
    // The shell executes the stand-in above and never reads the suffix as a command.
    bytes.resize(65533, b' ');
    bytes.extend_from_slice(tail);
    let next = bin.with_extension("new");
    fs::write(&next, bytes).unwrap();
    fs::set_permissions(&next, fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(next, bin).unwrap();
}

fn check_host(dir: &Path, attempts: usize, held: bool) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(dir.join("pool.sock")).unwrap();
    let home = dir.join("managed/agy/.check-3-0000000000000006");
    thread::spawn(move || {
        for _ in 0..attempts {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(HANG_GUARD)).unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["do"], "check");
            assert_eq!(request["run"]["id"], "0000000000000006");
            assert_eq!(request["run"].as_object().unwrap().len(), 4);
            fs::create_dir_all(home.join("tmp")).unwrap();
            let reply = |s: &mut UnixStream, state| writeln!(s, "{}", json!({"managed":state})).unwrap();
            let command = |s: &mut UnixStream, expected| {
                let mut byte = [0];
                s.read_exact(&mut byte).unwrap();
                assert_eq!(byte, [expected]);
            };
            reply(&mut s, "ok");
            command(&mut s, b'S');
            let pid = || fs::read_to_string(home.join("renewed")).unwrap().parse::<i32>().unwrap();
            if held {
                assert!(process(pid()).is_ok(), "the private program ended before its save");
            }
            reply(&mut s, "busy");
            command(&mut s, b'S');
            reply(&mut s, "ok");
            command(&mut s, b'F');
            if held {
                assert_eq!(process(pid()).unwrap_err().raw_os_error(), Some(libc::ESRCH));
            }
            fs::remove_dir_all(&home).unwrap();
            reply(&mut s, "ok");
        }
    })
}

#[test]
#[ignore = "live: an on-demand check against a private pool and an invented usage service"]
fn only_the_requested_program_reports_native_usage() {
    let Some(dir) = private("only_the_requested_program_reports_native_usage") else { return };
    let mock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    mock.set_nonblocking(true).unwrap();
    let bin = check_program(&dir, &format!(r#"
s = socket.create_connection(("127.0.0.1", {}))
s.sendall(b"sam")
print('{{"groups":[{{"name":"fictional private line","buckets":[{{"id":"studio","remaining_fraction":0.04}}]}}]}}')
"#, mock.local_addr().unwrap().port()));
    let socket = dir.join("pool.sock");
    let pool = PoolAt::Named(socket.clone());
    let stop = Cancel::new().unwrap();
    let run = |t: &Target| t.run(&pool, &dir, &bin, &stop, &|| Ok(Vec::new()), &|_, _| Duration::ZERO);
    let mut t = target();
    assert!(matches!(run(&t), Err(Failure::Unavailable)));
    assert!(!dir.join("managed").exists());
    assert!(!dir.join("pool.accounts").exists());
    assert!(mock.accept().is_err());
    fs::write(dir.join("pool.accounts"), b"fixture").unwrap();
    for program in [CliKind::Codex, CliKind::Claude, CliKind::Pi] {
        assert!(matches!(run(&Target { program, ..t.clone() }), Err(Failure::Unavailable)));
    }
    for version in ["", "1.5.21\n", "1.5.29\n", "unknown", "1.5.30-rc\n", "1.6.1", "v1.6.1\n", "1.6.1\n1.6.2\n", "01.6.1\n"] {
        install_program(&bin, version.as_bytes());
        assert!(matches!(run(&t), Err(Failure::Version | Failure::Older(_))), "an unverified program was allowed to request a lease");
    }
    // The program's own answer counts, never a version found in its bytes.
    install_stand_in(&bin, r#"sys.stdout.write("1.5.21\n")"#, b"\0LINUX\x001.5.31\n");
    assert_eq!(run(&t).err(), Some(Failure::Older([1, 5, 21])));
    install_stand_in(&bin, r#"sys.stdout.write("1.6.1\n"); sys.stdout.flush(); os._exit(3)"#, b"");
    assert_eq!(run(&t).err(), Some(Failure::Version), "a program that failed was believed");
    assert!(fs::read_dir(dir.join("reads")).unwrap().next().is_none(), "a version home was left behind");
    install_program(&bin, b"1.6.1\n");
    let demand = |t: Target| Arc::new(Demand {
        freshness: Duration::from_secs(60),
        current: std::sync::Mutex::new(Some(t)), stop: stop.clone(), decisions: Box::new(|_| {}),
    });
    let checks = Checks::default();
    assert!(checks.request(t.clone(), demand(t.clone()), Trigger::UnknownCandidate));
    assert!(checks.take().is_some());
    assert!(!checks.request(t.clone(), demand(t.clone()), Trigger::Disagreement));
    assert!(checks.take().is_none());
    let old = UnixListener::bind(&socket).unwrap();
    let host = thread::spawn(move || {
        for response in ["busy", "recover", "unsupported"] {
            let (mut s, _) = old.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            assert!(line.contains("\"check\""));
            writeln!(s, "{}", json!({"managed":response})).unwrap();
            if response == "recover" {
                let mut command = [0];
                s.read_exact(&mut command).unwrap();
                assert_eq!(command, [b'F']);
                writeln!(s, "{}", json!({"managed":"ok"})).unwrap();
            }
        }
    });
    assert!(matches!(run(&t), Err(Failure::Writer(State::Busy))));
    assert!(!checks.done(Some(Failure::Writer(State::Busy)), |_| {}));
    assert!(checks.released());
    assert!(!checks.released(), "a second release scheduled another worker");
    install_program(&bin, b"1.5.31\n");
    assert!(checks.take().is_some());
    assert!(checks.take().is_none(), "a repeated release started a second check");
    assert!(matches!(run(&t), Err(Failure::Writer(State::Retry))));
    checks.done(None, |_| {});
    host.join().unwrap();
    fs::remove_file(socket).unwrap();
    assert!(mock.accept().is_err());
    let host = check_host(&dir, 5, false);
    let db = crate::Db::open(dir.join("quota")).unwrap();
    let observe = |t: &Target, reading: crate::engine::check::Reading| {
        reading.record(t, &db, crate::db::quota::Clock { since: 0, now: i64::MAX }).unwrap()
    };
    for trigger in [Trigger::Missing, Trigger::StaleBoundary, Trigger::Reset] {
        assert!(checks.request(t.clone(), demand(t.clone()), trigger));
        let reading = run(&checks.take().unwrap().0).unwrap();
        checks.done(None, |_| {});
        match trigger {
            Trigger::Missing => t.generation += 1,
            Trigger::StaleBoundary => t.sign_in += 1,
            _ => t.buckets.push("team".into()),
        }
        assert!(observe(&t, reading).is_none(), "a late reading survived the change");
        t = target();
    }
    let late = run(&t).unwrap();
    install_program(&bin, b"1.10.0\n");
    assert!(observe(&t, late).is_none(), "an upgrade retained a reading from the old program");
    let result = observe(&t, run(&t).unwrap()).unwrap();
    assert_eq!(result.action, crate::db::quota::Action::Pause);
    assert_eq!(result.lowest.unwrap().remaining, 4.);
    host.join().unwrap();
    for _ in 0..5 {
        let (mut client, _) = mock.accept().unwrap();
        let mut marker = [0; 3];
        client.read_exact(&mut marker).unwrap();
        assert_eq!(marker, *b"sam");
    }
    assert!(mock.accept().is_err());
    fs::remove_file(dir.join("pool.sock")).unwrap();
    let peer = check_host(&dir, 3, false);
    for prefix in ["A fictional banner", "\x1b[31m", ""] {
        let program = check_program(&dir, &format!(r#"print('{}{{"groups":[{{"buckets":[{{"id":"studio","remaining_fraction":0.42}}]}}]}}')"#, prefix));
        let reply = t.run(&pool, &dir, &program, &stop, &|| Ok(Vec::new()), &|_, _| Duration::ZERO);
        if prefix.is_empty() {
            assert!(reply.is_ok(), "a PTY line ending lost the reading");
        } else {
            assert_eq!(reply.err(), Some(Failure::Output([1,5,30])));
        }
    }
    peer.join().unwrap();
    drop(db);
    for entry in fs::read_dir(&dir).unwrap().flatten() {
        if entry.file_name().as_encoded_bytes().starts_with(b"quota") && entry.path().is_file() {
            assert!(!String::from_utf8_lossy(&fs::read(entry.path()).unwrap()).contains("fictional private line"));
        }
    }
}

#[test]
#[ignore = "private process with standard input closed"]
fn a_quota_check_can_identify_the_program_with_standard_input_closed() {
    let name = "a_quota_check_can_identify_the_program_with_standard_input_closed";
    let Some(dir) = private_unreadable(name) else { return };
    fs::write(dir.join("pool.accounts"), b"fixture").unwrap();
    let bin = dir.join("agy");
    install_program(&bin, b"1.5.21\n");
    let pool = PoolAt::Named(dir.join("pool.sock"));
    let stop = Cancel::new().unwrap();
    // SAFETY: private_unreadable verified this single-test child's
    // parent and arguments. No other test shares this input.
    unsafe { libc::close(libc::STDIN_FILENO) };
    let result = target().run(&pool, &dir, &bin, &stop, &|| Ok(Vec::new()), &|_, _| Duration::ZERO);
    assert_eq!(result.err(), Some(Failure::Older([1, 5, 21])));
    println!("{}", ran_unreadable(name));
}

#[test]
#[ignore = "live: a private check from a process no other can read, as olo-armadad is"]
fn a_daemon_no_process_can_read_still_runs_the_installed_program() {
    let name = "a_daemon_no_process_can_read_still_runs_the_installed_program";
    let Some(dir) = private_unreadable(name) else { return };
    fs::write(dir.join("pool.accounts"), b"fixture").unwrap();
    // (The stand-in is a script: its interpreter opens it again by the path the kernel
    // hands it. Asked `--version` it says 1.5.30, and `usage --json` the reading below.)
    let bin = check_program(&dir, r#"print('{"groups":[{"buckets":[{"id":"studio","remaining_fraction":0.42}]}]}')"#);
    let pool = PoolAt::Named(dir.join("pool.sock"));
    let stop = Cancel::new().unwrap();
    let host = check_host(&dir, 1, false);
    let t = target();
    // (Read before the stand-in host is waited for: a check that failed at its version
    // ask never reaches the host, which would wait out its guard and hide why.)
    let reading = t.run(&pool, &dir, &bin, &stop, &|| Ok(Vec::new()), &|_, _| Duration::ZERO).unwrap_or_else(|why| panic!("the installed program's usage wasn't read: {why:?}"));
    host.join().unwrap();
    let db = crate::Db::open(dir.join("quota")).unwrap();
    let result = reading.record(&t, &db, crate::db::quota::Clock { since: 0, now: i64::MAX }).unwrap().unwrap();
    assert_eq!(result.lowest.unwrap().remaining, 42.);
    println!("{}", ran_unreadable(name));
}

#[test]
#[ignore = "live: injected deadline, cancellation and oversized output from a private program"]
fn a_check_saves_before_stop_and_only_timeout_retries() {
    let Some(dir) = private("a_check_saves_before_stop_and_only_timeout_retries") else { return };
    fs::write(dir.join("pool.accounts"), b"fixture").unwrap();
    let pool = PoolAt::Named(dir.join("pool.sock"));
    let host = check_host(&dir, 4, true);
    for reason in [Failure::Timeout, Failure::Writer(State::Cancelled), Failure::Unknown] {
        let count = if reason == Failure::Unknown { 1_048_577 } else { 1 };
        let bin = check_program(&dir, &format!(r#"
Path("renewed").write_text(str(os.getpid()))
print("x" * {count}, flush=True)
sys.stdin.readline()
"#));
        let stop = Cancel::new().unwrap();
        let elapsed = |_: std::time::Instant, n| {
            if n > 0 {
                if reason == Failure::Timeout { return Duration::from_secs(30) }
                if reason == Failure::Writer(State::Cancelled) { stop.cancel() }
            }
            Duration::ZERO
        };
        let result = target().run(&pool, &dir, &bin, &stop, &|| Ok(Vec::new()), &elapsed);
        assert_eq!(result.err(), Some(reason));
    }
    host.join().unwrap();
}

#[test]
#[ignore = "live: a private program that hangs when asked its version"]
fn cancelling_a_version_ask_ends_the_program_and_its_children() {
    let Some(dir) = private("cancelling_a_version_ask_ends_the_program_and_its_children") else { return };
    // As olo-armadad is: its children can't open its `/proc/PID/fd`.
    // SAFETY: prctl with integers, in this test's own process.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
    fs::write(dir.join("pool.accounts"), b"fixture").unwrap();
    let bin = dir.join("agy");
    install_stand_in(
        &bin,
        r#"
child = subprocess.Popen(["/bin/sleep", "infinity"])
told = Path(__file__).with_name("asked")
told.with_suffix(".new").write_text(f"{os.getpid()} {child.pid}")
os.rename(told.with_suffix(".new"), told)
signal.pause()
"#,
        b"",
    );
    let stop = Cancel::new().unwrap();
    let (send, answer) = mpsc::channel();
    let asking = thread::spawn({
        let (dir, stop) = (dir.clone(), stop.clone());
        move || {
            let pool = PoolAt::Named(dir.join("pool.sock"));
            let _ = send.send(target().run(&pool, &dir, &bin, &stop, &|| Ok(Vec::new()), &|_, _| Duration::ZERO).err());
        }
    });
    let guard = std::time::Instant::now() + HANG_GUARD;
    let asked = loop {
        if let Ok(pids) = fs::read_to_string(dir.join("asked")) {
            break pids;
        }
        if let Ok(early) = answer.recv_timeout(Duration::from_millis(10)) {
            panic!("the program was not asked its version: {early:?}");
        }
        assert!(std::time::Instant::now() < guard, "the stand-in did not start within the hang guard");
    };
    let held: Vec<_> = asked.split(' ').map(|pid| process(pid.parse().unwrap()).unwrap()).collect();
    assert_eq!(held.len(), 2);
    stop.cancel();
    assert_eq!(answer.recv_timeout(HANG_GUARD).unwrap(), Some(Failure::Writer(State::Cancelled)));
    asking.join().unwrap();
    for process in &held {
        let mut ended = libc::pollfd { fd: process.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: poll reads and writes the one valid entry.
        assert_eq!(unsafe { libc::poll(&mut ended, 1, HANG_GUARD.as_millis() as i32) }, 1, "the cancelled ask left a process");
    }
    assert!(fs::read_dir(dir.join("reads")).unwrap().next().is_none(), "the cancelled ask left its home");
}

fn check_fixture(dir: &Path) -> (Arc<crate::ArmadaEngine>, PathBuf, PathBuf) {
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(dir.join("run")).unwrap();
    let state = dir.join("state");
    let temp = crate::temp::AccountTemp::find(&home, &state, None);
    let socket = dir.join("pool.sock");
    let engine = crate::ArmadaEngine::open(state, dir.join("daemon"), home.clone(), "sam".into(), None, temp, PoolAt::Named(socket.clone())).unwrap();
    let cli = CliKind::Antigravity;
    let bin = check_program(dir, r#"
print('{"groups":[{"buckets":[{"id":"studio","remaining_fraction":0.42}]}]}')
"#);
    engine.agy_auth.override_cli(cli, bin.clone());
    (engine, bin, socket)
}

fn caller(freshness: Duration) -> (Arc<Demand>, mpsc::Receiver<std::result::Result<crate::db::quota::Decision, Failure>>) {
    let (send, answers) = mpsc::channel();
    let demand = Arc::new(Demand {
        freshness, current: std::sync::Mutex::new(Some(target())), stop: Cancel::new().unwrap(), decisions: Box::new(move |result| { let _ = send.send(result); }),
    });
    (demand, answers)
}

#[test]
#[ignore = "live: one queued check after the ordinary writer releases its folder"]
fn the_last_writer_wakes_one_check_even_if_busy_arrives_late() {
    let Some(dir) = private("the_last_writer_wakes_one_check_even_if_busy_arrives_late") else { return };
    let (engine, bin, socket) = check_fixture(&dir);
    let home = dir.join("home");
    let cli = CliKind::Antigravity;
    let (demand, answers) = caller(Duration::from_secs(60));
    engine.request_quota(demand.clone(), Trigger::Missing);
    assert!(!dir.join("managed").exists() && !dir.join("pool.accounts").exists());

    let (checks, peer) = quota_peer(&socket, Arc::new(std::sync::atomic::AtomicBool::new(true)));
    fs::write(dir.join("pool.accounts"), "fixture").unwrap();
    let selection = Selection { cli, generation: 3, id: "0000000000000001", operation: "0000000000000002" };
    let ordinary = selection.root(&engine.pool, &home).unwrap();
    fs::create_dir_all(ordinary.join(".gemini/antigravity-cli")).unwrap();
    let launch = Launch { selection, pool: &engine.pool, home: &home, carried: &[], workspace: None, bucket: Some("studio") };
    let mut cfg = config(&dir);
    cfg.init = Some(dir.join("oa"));
    let mut store = Store::of(&home, "/studio", &Default::default(), &dir);
    let notify = engine.clone();
    let report = move |s| notify.writer_outcome(cli, s);
    let session = launch.prepare_with(&mut cfg, &mut store, Cancel::new().unwrap(), report, |_, _| Ok(()), || Ok(vec![])).unwrap();
    assert!(engine.admit_program(cli).is_err());
    let pushes = engine.subscribe_push();
    assert!(engine.provider_configs().iter().any(|p| p.cli == cli && p.quota_issue.is_none()));
    install_program(&bin, b"1.5.29\n");
    engine.request_quota(demand.clone(), Trigger::Missing);
    assert_eq!(answers.recv_timeout(HANG_GUARD).expect("missing version decision").err(), Some(Failure::Older([1,5,29])));
    let latest = || pushes.try_iter().find_map(|p| match p {
        olo_armada_proto::ServerPush::ProvidersUpdated(rows) => rows.into_iter().find(|p| p.cli == cli).map(|p| p.quota_issue),
        _ => None,
    });
    assert_eq!(latest(), Some(Some(olo_armada_proto::QuotaIssue::Older { version: [1,5,29] })), "the open Providers tab missed the reason");
    install_program(&bin, b"1.5.30\n");
    engine.request_quota(demand.clone(), Trigger::Missing);
    let mut busy = checks.recv_timeout(HANG_GUARD).expect("the queued check did not reach the writer");
    let (next, result) = caller(Duration::from_secs(60));
    engine.request_quota(next, Trigger::Disagreement);
    *demand.current.lock().unwrap() = None;
    drop(demand);
    install_program(&bin, b"1.5.31\n");
    session.finish(Left::Nothing).unwrap();
    writeln!(busy, r#"{{"managed":"busy"}}"#).unwrap();
    let check = checks.recv_timeout(HANG_GUARD).expect("no check after release");
    finish_check(check, &dir, &target().account, || {});
    assert_eq!(answers.recv_timeout(HANG_GUARD).unwrap().err(), Some(Failure::Writer(State::Cancelled)));
    let result = result.recv_timeout(HANG_GUARD).expect("the second caller lost the release");
    assert_eq!(result.expect("release did not retry a busy check").lowest.unwrap().remaining, 42.);
    assert!(answers.recv_timeout(HANG_GUARD).is_err_and(|e| e == mpsc::RecvTimeoutError::Disconnected));
    assert_eq!(latest(), Some(None), "the old explanation survived a successful check");
    writeln!(UnixStream::connect(socket).unwrap(), r#"{{"do":"end"}}"#).unwrap();
    peer.join().unwrap();
}

fn quota_peer(socket: &Path, managed: Arc<std::sync::atomic::AtomicBool>) -> (mpsc::Receiver<UnixStream>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(socket).unwrap();
    let (send, checks) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut watches = Vec::new();
        let mut writer = None;
        for mut s in listener.incoming().flatten() {
            s.set_read_timeout(Some(HANG_GUARD)).unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            match request["do"].as_str().unwrap() {
                "watch" => watches.push(s),
                "view" => {
                    let held = if managed.load(std::sync::atomic::Ordering::Acquire) { json!({"agy":"managed"}) } else { json!({}) };
                    writeln!(s, "{}", json!({"version":3,"account_pool_revision":1,"account_pool":{"revision":1,"held":held}})).unwrap();
                }
                "manage" => writer = Some(thread::spawn(move || save_and_finish(s, || {}))),
                "check" => send.send(s).unwrap(),
                "end" => break,
                _ => panic!("unexpected pool request"),
            }
        }
        if let Some(handle) = writer { handle.join().unwrap() }
    });
    (checks, peer)
}

fn finish_check(check: UnixStream, dir: &Path, id: &str, before_ack: impl Fn()) {
    fs::create_dir_all(dir.join(format!("managed/agy/.check-3-{id}/tmp"))).unwrap();
    save_and_finish(check, before_ack);
}

fn save_and_finish(mut check: UnixStream, before_ack: impl Fn()) {
    check.set_read_timeout(Some(HANG_GUARD)).unwrap();
    writeln!(check, r#"{{"managed":"ok"}}"#).unwrap();
    for &command in b"SF" {
        let mut byte = [0];
        check.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [command]);
        if command == b'F' { before_ack() }
        writeln!(check, r#"{{"managed":"ok"}}"#).unwrap();
    }
}

#[test]
#[ignore = "live: private writer, independent quota callers and a changing program"]
fn waiting_for_the_writer_keeps_each_callers_selection_and_freshness() {
    let Some(dir) = private("waiting_for_the_writer_keeps_each_callers_selection_and_freshness") else { return };
    let (engine, bin, socket) = check_fixture(&dir);
    let cli = CliKind::Antigravity;
    let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (checks, peer) = quota_peer(&socket, held.clone());
    fs::write(dir.join("pool.accounts"), "fixture").unwrap();
    assert!(engine.admit_program(cli).is_err());
    let issue = || engine.provider_configs().into_iter().find(|p| p.cli == cli).unwrap().quota_issue;
    let release = || engine.writer_outcome(cli, State::Released);
    let wait = || {
        let (demand, answers) = caller(Duration::MAX);
        engine.request_quota(demand.clone(), Trigger::Missing);
        let mut request = checks.recv_timeout(HANG_GUARD).expect("missing check request");
        writeln!(request, r#"{{"managed":"busy"}}"#).unwrap();
        assert_eq!(answers.recv_timeout(HANG_GUARD).unwrap().err(), Some(Failure::Writer(State::Busy)));
        (demand, answers)
    };
    let (first, answers) = wait();
    let (short, stale) = caller(Duration::ZERO);
    let (changed, old) = caller(Duration::MAX);
    let (cancel, stopped) = caller(Duration::MAX);
    let (other, fresh) = caller(Duration::MAX);
    for work in [&first, &short, &changed, &cancel, &other] {
        engine.request_quota(work.clone(), Trigger::Reset);
    }
    changed.current.lock().unwrap().as_mut().unwrap().sign_in += 1;
    cancel.stop.cancel();
    release();
    let check = checks.recv_timeout(HANG_GUARD).expect("writer release did not start the check");
    finish_check(check, &dir, &target().account, || engine.turn_clock(5000));
    drop((first, short, changed, cancel, other));
    for reply in [answers, fresh] {
        assert_eq!(reply.recv_timeout(HANG_GUARD).unwrap().unwrap().lowest.unwrap().remaining, 42.);
        assert!(matches!(reply.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Disconnected)));
    }
    assert!(stale.recv_timeout(HANG_GUARD).unwrap().unwrap().lowest.is_none());
    for reply in [old, stopped] {
        assert_eq!(reply.recv_timeout(HANG_GUARD).unwrap().err(), Some(Failure::Writer(State::Cancelled)));
    }
    assert!(checks.try_recv().is_err());

    use olo_armada_proto::QuotaIssue;
    let (missing, answer) = caller(Duration::MAX);
    missing.current.lock().unwrap().as_mut().unwrap().buckets.clear();
    engine.request_quota(missing, Trigger::Missing);
    assert_eq!(answer.recv_timeout(HANG_GUARD).unwrap().err(), Some(Failure::Unavailable));
    assert_eq!(issue(), Some(QuotaIssue::Unavailable));

    let (_, answer) = wait();
    install_program(&bin, b"unknown\n");
    release();
    assert!(answer.recv_timeout(HANG_GUARD).unwrap().is_err());
    assert_eq!(issue(), Some(QuotaIssue::Version));

    install_program(&bin, b"1.5.31\n");
    let (_, answer) = wait();
    held.store(false, std::sync::atomic::Ordering::Release);
    release();
    assert_eq!(answer.recv_timeout(HANG_GUARD).unwrap().err(), Some(Failure::Writer(State::Cancelled)));
    assert_eq!(issue(), None);
    held.store(true, std::sync::atomic::Ordering::Release);
    assert!(engine.admit_program(cli).is_err());
    assert_eq!(issue(), None, "a version warning survived loss of ownership");
    writeln!(UnixStream::connect(socket).unwrap(), r#"{{"do":"end"}}"#).unwrap();
    peer.join().unwrap();
}

#[test]
#[ignore = "live: replace ownership between two replies to one private check"]
fn returning_to_account_pool_retires_a_reading_already_out_of_the_queue() {
    let Some(dir) = private("returning_to_account_pool_retires_a_reading_already_out_of_the_queue") else { return };
    let (engine, _, socket) = check_fixture(&dir);
    let cli = CliKind::Antigravity;
    let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (checks, peer) = quota_peer(&socket, held.clone());
    fs::write(dir.join("pool.accounts"), "fixture").unwrap();
    assert!(engine.admit_program(cli).is_err());
    let (first, a) = caller(Duration::MAX);
    let (second, b) = caller(Duration::MAX);
    engine.request_quota(first.clone(), Trigger::Missing);
    let check = checks.recv_timeout(HANG_GUARD).expect("missing check request");
    engine.request_quota(second.clone(), Trigger::Disagreement);
    // The first reply proves the worker took both callers out of the
    // queue. Hold the second selection until the program comes back.
    let selection = second.current.lock().unwrap();
    let t = target();
    finish_check(check, &dir, &t.account, || *first.current.lock().unwrap() = None);
    assert_eq!(a.recv_timeout(HANG_GUARD).unwrap().err(), Some(Failure::Writer(State::Cancelled)));
    held.store(false, std::sync::atomic::Ordering::Release);
    assert!(engine.admit_program(cli).is_ok());
    held.store(true, std::sync::atomic::Ordering::Release);
    assert!(engine.admit_program(cli).is_err());
    drop(selection);
    let reply = b.recv_timeout(HANG_GUARD).unwrap();
    use crate::db::quota::{Account, Clock};
    let account = Account { program: cli, id: &t.account, generation: t.generation, sign_in: t.sign_in };
    let saved = account.observe(&engine.db, Clock { now: i64::MAX, since: 0 }, &["studio"], vec![], false).unwrap();
    writeln!(UnixStream::connect(socket).unwrap(), r#"{{"do":"end"}}"#).unwrap();
    peer.join().unwrap();
    assert_eq!((reply.err(), saved.lowest), (Some(Failure::Writer(State::Cancelled)), None));
}

#[test]
#[ignore = "live: an upgrade during a private check whose queue has been retired"]
fn a_retired_check_cannot_retry_with_the_replacement_program() {
    let Some(dir) = private("a_retired_check_cannot_retry_with_the_replacement_program") else { return };
    let (engine, bin, socket) = check_fixture(&dir);
    let cli = CliKind::Antigravity;
    let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (checks, peer) = quota_peer(&socket, held.clone());
    fs::write(dir.join("pool.accounts"), "fixture").unwrap();
    assert!(engine.admit_program(cli).is_err());
    let (work, answers) = caller(Duration::MAX);
    engine.request_quota(work, Trigger::Missing);
    let check = checks.recv_timeout(HANG_GUARD).expect("missing first attempt");
    let t = target();
    finish_check(check, &dir, &t.account, || {
        held.store(false, std::sync::atomic::Ordering::Release);
        assert!(engine.admit_program(cli).is_ok());
        held.store(true, std::sync::atomic::Ordering::Release);
        assert!(engine.admit_program(cli).is_err());
        install_program(&bin, b"1.5.31\n");
    });
    // Answer any unexpected retry so that the last sender can drop.
    let retries = thread::spawn(move || {
        let mut count = 0;
        for mut s in checks {
            writeln!(s, r#"{{"managed":"unsupported"}}"#).unwrap();
            count += 1;
        }
        count
    });
    assert_eq!(answers.recv_timeout(HANG_GUARD).unwrap().err(), Some(Failure::Writer(State::Cancelled)));
    assert!(matches!(answers.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Disconnected)));
    assert!(engine.provider_configs().iter().any(|row| row.cli == cli && row.quota_issue.is_none()));
    use crate::db::quota::{Account, Clock};
    let account = Account { program: cli, id: &t.account, generation: t.generation, sign_in: t.sign_in };
    assert!(account.observe(&engine.db, Clock { now: i64::MAX, since: 0 }, &["studio"], vec![], false).unwrap().lowest.is_none());
    writeln!(UnixStream::connect(socket).unwrap(), r#"{{"do":"end"}}"#).unwrap();
    peer.join().unwrap();
    assert_eq!(retries.join().unwrap(), 0, "a retired worker requested another lease");
}

#[test]
fn a_legacy_or_mismatched_directory_cannot_nominate_a_standby() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pool.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let pool = PoolAt::Named(path);
    let id = "0000000000000001";
    let spare = "0000000000000002";
    let server = thread::spawn(move || {
        let legacy = json!({"managed":"ok","generation":3,"active":id,"accounts":[
            {"id":id,"sign_in":1,"revision":2}, {"id":spare,"sign_in":2,"revision":4}
        ]});
        let mut saved = legacy.clone();
        saved["provider"] = "codex".into();
        saved["revision"] = 1.into();
        saved["accounts"][0]["disabled"] = false.into();
        saved["accounts"][1]["disabled"] = true.into();
        let mut wrong = saved.clone();
        wrong["provider"] = "agy".into();
        let mut future = saved.clone();
        future["revision"] = 2.into();
        let mut disabled = saved.clone();
        disabled["active"] = spare.into();
        for reply in [legacy, wrong, future, disabled, saved] {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(HANG_GUARD)).unwrap();
            assert_eq!(read_reply(&peer).unwrap(), json!({"do":"native_directory","provider":"codex","revision":1}));
            writeln!(peer, "{reply}").unwrap();
        }
    });
    for _ in 0..4 {
        assert!(matches!(pool.directory(CliKind::Codex), Err(Conflict)));
    }
    let directory = pool.directory(CliKind::Codex).unwrap();
    server.join().unwrap();
    let roster = directory.eligible();
    assert_eq!(roster.accounts.len(), 1);
    assert_eq!(roster.active().unwrap().id, id);
}

#[test]
fn only_an_unambiguous_roster_can_select_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pool.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let pool = PoolAt::Named(path);
    let first = "0000000000000001";
    let second = "0000000000000002";
    let saved = json!({"managed":"ok","generation":3,"active":second,"accounts":[
        {"id":first,"sign_in":1,"revision":2}, {"id":second,"sign_in":2,"revision":4}
    ]});
    let mut duplicate = saved.clone();
    duplicate["accounts"][0]["id"] = second.into();
    let mut missing = saved.clone();
    missing["active"] = "0000000000000003".into();
    let mut stale = saved.clone();
    stale["accounts"][1]["revision"] = 1.into();
    let server = thread::spawn(move || {
        for reply in [duplicate, missing, stale, saved] {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(HANG_GUARD)).unwrap();
            assert_eq!(read_reply(&peer).unwrap(), json!({"do":"native_roster","provider":"codex"}));
            writeln!(peer, "{reply}").unwrap();
        }
    });
    for _ in 0..3 {
        assert!(matches!(pool.roster(CliKind::Codex), Err(Conflict)));
    }
    let roster = pool.roster(CliKind::Codex).unwrap();
    server.join().unwrap();
    assert_eq!(roster.accounts[0].id, first);
    let active = roster.active().unwrap();
    assert_eq!((active.id.as_str(), active.sign_in, active.revision), (second, 2, 4));
}

#[test]
fn a_refused_update_returns_the_same_writer_to_the_running_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("auth.json");
    let (saw_change, saved) = mpsc::channel();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let writer = thread::spawn(move || {
        let mut command = [0u8; 1];
        let mut commands = Vec::new();
        loop {
            peer.read_exact(&mut command).unwrap();
            commands.push(command[0]);
            let changed = command[0] == b'S' && fs::read(&record).is_ok_and(|data| data == b"written while parked");
            writeln!(peer, r#"{{"managed":"ok"}}"#).unwrap();
            if changed {
                saw_change.send(()).unwrap();
            }
            if command[0] == b'F' {
                return commands;
            }
        }
    });
    let (events, rx) = mpsc::channel();
    let session = Session::observe(stream.into(), CliKind::Codex, dir.path().into(), Cancel::new().unwrap(), move |event| {
        events.send(event).unwrap();
    }, || Ok(vec![])).unwrap();
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), Saved);
    let parked = session.park().unwrap();
    let mut wrong = parked.lend().unwrap();
    wrong.inode ^= 1;
    // SAFETY: this is the test's duplicate socket. A mismatched receipt
    // must leave the descriptor in the parked writer.
    assert!(unsafe { wrong.take() }.is_err());
    assert!(parked.stream.as_ref().unwrap().peer_addr().is_ok());
    fs::write(dir.path().join("auth.json"), b"written while parked").unwrap();
    drop(parked);
    saved.recv_timeout(HANG_GUARD).expect("the original writer never saw the change");
    session.finish(Left::Nothing).unwrap();
    // The first read, parking and the change each save. A shared watch
    // overflow can request more saves before the one final release.
    let commands = writer.join().unwrap();
    let saves = commands.strip_suffix(b"F").expect("missing final save");
    assert!(saves.len() >= 3 && saves.iter().all(|&c| c == b'S'), "{commands:?}");
    let mut replies: Vec<_> = rx.try_iter().collect();
    assert_eq!(replies.pop(), Some(State::Released));
    assert_eq!(replies, vec![Saved; saves.len() - 2]);
}

#[test]
fn only_the_named_managed_claude_record_confirms_a_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::of(dir.path(), "/studio", &Default::default(), dir.path());
    let personal = store.claude_transcript("/studio", "kim");
    store.managed(CliKind::Claude, &dir.path().join("managed"));
    let record = store.claude_transcript("/studio", "kim");
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    let confirmed = |path: &Path| store.claude_recorded("/studio", "kim", path.to_str().unwrap());
    for partial in ["", "{\"sessionId\":\"kim\"}", "{\"sessionId\":\"sam\"}\n", "{\"sessionId\":\"kim\"}\n{\"sessionId\":\"sam\"}\n"] {
        fs::write(&record, partial).unwrap();
        assert!(!confirmed(&record));
    }
    fs::write(&record, "{\"sessionId\":\"kim\"}\n").unwrap();
    assert!(!confirmed(&personal));
    assert!(confirmed(&record));
}

#[test]
#[ignore = "live: test inheritable sockets only in a private child"]
fn an_update_waits_for_the_pending_write_and_keeps_the_lease_open() {
    let Some(_root) = private("an_update_waits_for_the_pending_write_and_keeps_the_lease_open") else { return };
    use std::os::fd::IntoRawFd;
    let dir = tempfile::tempdir().unwrap();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    peer.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let (arrived, writing) = mpsc::channel();
    let (release, barrier) = mpsc::channel();
    let writer = thread::spawn(move || {
        let mut command = [0u8; 1];
        for (i, &expected) in b"SSSSSF".iter().enumerate() {
            peer.read_exact(&mut command).unwrap();
            assert_eq!(command, [expected]);
            if i == 0 {
                arrived.send(()).unwrap();
                barrier.recv_timeout(HANG_GUARD).unwrap();
            }
            writeln!(peer, r#"{{"managed":"ok"}}"#).unwrap();
        }
    });
    let observe = |stream: UnixStream| Session::observe(stream.into(), CliKind::Codex, dir.path().into(), Cancel::new().unwrap(), |_| {}, || Ok(vec![])).unwrap();
    let old = observe(stream);
    writing.recv_timeout(HANG_GUARD).unwrap();
    assert!(old.events.try_send(Event::Files).is_ok());
    let (reply, parked) = mpsc::channel();
    assert!(old.events.try_send(Event::Park(reply)).is_ok(), "a file event blocked the update");
    release.send(()).unwrap();
    let parked = parked.recv_timeout(HANG_GUARD).unwrap();
    let inherit = |parked: &Parked| {
        let plan = parked.lend().unwrap();
        // SAFETY: the parked stream owns this descriptor through both calls.
        let flags = || unsafe { libc::fcntl(plan.fd, libc::F_GETFD) };
        assert_eq!(flags(), libc::FD_CLOEXEC, "a launch during update would inherit the writer");
        parked.inherit().unwrap();
        assert_eq!(flags(), 0);
        plan
    };
    // A failed exec drops the duplicate. The old writer can save again.
    inherit(&parked);
    drop(parked);
    let parked = old.park().unwrap();
    let plan = inherit(&parked);
    drop(old.watch);
    drop(old.events);
    let Parked { stream, _resume, .. } = parked;
    let fd = stream.unwrap().into_raw_fd();
    assert_eq!(fd, plan.fd);
    drop(_resume);
    assert_eq!(old.worker.join().unwrap(), Err(Uncertain));
    // SAFETY: the test just gave ownership of this socket to the plan.
    let inherited = unsafe { plan.take() }.unwrap();
    let new = observe(inherited);
    new.finish(Left::Nothing).unwrap();
    writer.join().unwrap();
}

#[test]
fn a_managed_restart_can_resume_only_a_verified_conversation_in_its_own_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("managed");
    let home = dir.path().join("home");
    let mut store = Store::of(&home, "/studio", &Default::default(), dir.path());
    let cli = CliKind::Codex;
    store.managed(cli, &root);
    let sessions = store.codex_sessions().join("2026/12/14");
    fs::create_dir_all(&sessions).unwrap();
    let record = sessions.join("rollout-2026-12-14T09-00-00-kim.jsonl");
    let verified = || crate::conversations::managed_record(cli, &store, "/studio", "kim");
    assert!(!verified());
    for (id, cwd, matches) in [("kim", "/garden", false), ("sam", "/studio", false), ("kim", "/studio", true)] {
        let header = json!({"type":"session_meta", "payload":{"id":id, "cwd":cwd}});
        fs::write(&record, format!("{header}\n")).unwrap();
        assert_eq!(verified(), matches);
    }
    fs::copy(&record, sessions.join("rollout-2026-12-13T09-00-00-kim.jsonl")).unwrap();
    assert!(!verified());
    let mut config = config(dir.path());
    config.argv.splice(1..1, ["resume".into(), "kim".into()]);
    let restart = |cfg: &mut PtySpawnConfig, session| bind(cli, &root, cfg, &home, None, session);
    assert_eq!(restart(&mut config.clone(), None), Err(Override));
    assert_eq!(restart(&mut config.clone(), Some("sam")), Err(Override));
    let mut twice = config.clone();
    twice.argv.extend(["resume".into(), "kim".into()]);
    assert_eq!(restart(&mut twice, Some("kim")), Err(Override));
    assert_eq!(restart(&mut config, Some("kim")), Ok(()));
    assert!(!config.allow_token_pool);
    assert_eq!(config.env[OsStr::new("CODEX_HOME")], root);
}

impl Session {
    pub(crate) fn for_update_test(stream: UnixStream, root: &Path) -> Self {
        Self::observe(stream.into(), CliKind::Codex, root.to_owned(), Cancel::new().unwrap(), |_| {}, || Ok(vec![])).unwrap()
    }
}

#[test]
#[ignore = "live: a private program changes the shape of its reply"]
fn an_unreadable_version_waits_for_an_upgrade_before_trying_again() {
    let Some(dir) = private("an_unreadable_version_waits_for_an_upgrade_before_trying_again") else { return };
    let (engine, bin, socket) = check_fixture(&dir);
    let (checks, peer) = quota_peer(&socket, Arc::new(std::sync::atomic::AtomicBool::new(true)));
    fs::write(dir.join("pool.accounts"), "fixture").unwrap();
    assert!(engine.admit_program(CliKind::Antigravity).is_err());
    let request = || {
        let (demand, answers) = caller(Duration::from_secs(60));
        engine.request_quota(demand, Trigger::Missing);
        answers
    };
    let script = dir.join("worker.py");
    let good = fs::read(&script).unwrap();
    fs::write(&script, "print('unexpected banner')\n").unwrap();
    install_program(&bin, b"1.5.31\n");
    let failed = request();
    finish_check(checks.recv_timeout(HANG_GUARD).unwrap(), &dir, &target().account, || {});
    let output = Some(Failure::Output([1, 5, 31]));
    assert_eq!(failed.recv_timeout(HANG_GUARD).unwrap().err(), output);
    fs::write(script, good).unwrap();
    install_program(&bin, b"1.5.31\n");
    assert_eq!(request().recv_timeout(HANG_GUARD).unwrap().err(), output);
    assert!(checks.try_recv().is_err());
    install_program(&bin, b"1.5.32\n");
    let fresh = request();
    finish_check(checks.recv_timeout(HANG_GUARD).unwrap(), &dir, &target().account, || {});
    assert_eq!(fresh.recv_timeout(HANG_GUARD).unwrap().unwrap().lowest.unwrap().remaining, 42.);
    writeln!(UnixStream::connect(socket).unwrap(), r#"{{"do":"end"}}"#).unwrap();
    peer.join().unwrap();
}

#[test]
fn a_switch_needs_preflight_and_an_exact_reopened_roster() {
    use crate::db::handoff::change::Switch;
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("pool.sock");
    let peer = UnixListener::bind(&socket).unwrap();
    let pool = PoolAt::Named(socket);
    let version = |id: &str| Version { id: id.into(), revision: 3, sign_in: 2 };
    let change = Switch { operation: "0000000000000001".into(), from: version("000000000000000a"), to: version("000000000000000b") };
    let cli = CliKind::Claude;
    let manager = std::thread::spawn(move || {
        for attempt in 0..4 {
            let (mut stream, _) = peer.accept().unwrap();
            stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["do"], "native_switch");
            assert_eq!(request["change"]["from"]["revision"], 3);
            assert_eq!(request["change"]["operation"], "0000000000000001");
            if attempt < 2 {
                writeln!(stream, "{}", json!({"managed":"staged"})).unwrap();
                let mut command = [0];
                if attempt == 0 {
                    assert_eq!(stream.read(&mut command).unwrap(), 0);
                    continue;
                }
                stream.read_exact(&mut command).unwrap();
                assert_eq!(command, *b"P");
                // Drop the connection after publication. A retry must
                // confirm that operation without repeating the publish.
                continue;
            }
            writeln!(stream, "{}", json!({"managed":"ok"})).unwrap();
            drop(stream);
            let (mut stream, _) = peer.accept().unwrap();
            stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["do"], "native_roster");
            writeln!(stream, "{}", json!({"managed":"ok","generation":5,"active":"000000000000000b",
                "accounts":[{"id":"000000000000000b","revision":3,"sign_in": if attempt == 2 {3} else {2}}]})).unwrap();
        }
    });
    for attempt in 0..4 {
        let result = pool.switch_native(cli, 4, &change, temp.path(), |root| {
            assert!(root.ends_with("5-000000000000000b"));
            if attempt == 0 { Err(State::SettingsChanged) } else { Ok(()) }
        }, |stream| {
            assert_eq!(attempt, 1);
            stream.write_all(b"P").map_err(|_| Retry)
        });
        assert_eq!(result, [Err(State::SettingsChanged), Err(Retry), Err(Conflict), Ok(())][attempt]);
    }
    manager.join().unwrap();
}

#[test]
fn a_desktop_with_scheduling_permission_does_not_block_the_managed_writer() {
    let proc = tempfile::tempdir().unwrap();
    let dir = proc.path();
    let root = dir.join("account");
    fs::create_dir(&root).unwrap();
    let denied = || writes_in(dir, &root, "CODEX_HOME", Err(io::Error::from_raw_os_error(libc::EACCES)));
    for (name, command, permitted, desktop) in [
        ("olo-session", "olo-session\0", 0x80_0000, true),
        ("olo-session", "/opt/olo/olo-session\0--tty-udev\0", 0x80_0000, true),
        ("olo-app-server", "/opt/olo/olo-app-server\0--tty-udev\0", 0x80_0000, true),
        ("olo-session", "olo-session\0--headless\x001280x800\0", 0x80_0000, false),
        ("olo-session", "olo-session\0", 0, false),
        ("olo-session", "olo-session\0", 0x80_0001, false),
        ("olo-session", "olo-session\0--tty-udev", 0x80_0000, false),
        ("codex", "olo-session\0", 0x80_0000, false),
        ("olo-session", "/bin/codex\0", 0x80_0000, false),
    ] {
        fs::write(dir.join("status"), format!("Name:\t{name}\nCapPrm:\t{permitted:016x}\nCapEff:\t0000000000800000\n")).unwrap();
        fs::write(dir.join("cmdline"), command).unwrap();
        if desktop {
            assert!(!denied().unwrap(), "{command:?}");
            let failed = writes_in(dir, &root, "CODEX_HOME", Err(io::Error::from_raw_os_error(libc::EIO)));
            assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::EIO));
            fs::write(dir.join("environ"), format!("CODEX_HOME={}\0", root.display())).unwrap();
            assert!(writes_in(dir, &root, "CODEX_HOME", fs::File::open(dir.join("environ"))).unwrap());
        } else {
            assert_eq!(denied().unwrap_err().kind(), io::ErrorKind::PermissionDenied, "{command:?}");
        }
    }
}

#[test]
fn an_unrelated_private_process_does_not_block_a_mode_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cmdline");
    let program = fs::metadata(dir.path()).unwrap();
    let check = |kind: io::ErrorKind| matches_client(dir.path(), CliKind::Codex, &program, Err(kind.into()));
    fs::write(&path, b"/usr/bin/private-agent\0codex\0").unwrap();
    assert!(!check(io::ErrorKind::PermissionDenied).unwrap());
    fs::write(&path, b"/fictional/bin/codex\0--version\0").unwrap();
    assert!(check(io::ErrorKind::PermissionDenied).unwrap());
    assert_eq!(check(io::ErrorKind::InvalidData).unwrap_err().kind(), io::ErrorKind::InvalidData);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(check(io::ErrorKind::PermissionDenied).is_err());
}
