//! Where an agent keeps what it keeps, now that no sandbox shows it a folder of its own in
//! place of the account's: its `XDG_STATE_HOME` is the daemon's own (a harness's sign-in and
//! locks are the account's, as they are where a person runs it), and its screens keep theirs
//! in a folder of the agent's own (`OLO_SCREENS_STATE`), so two agents' screens of one name
//! are two. The daemon lists each agent's screens with the folder its run finds them in, and
//! what it runs for them there is given the same. A manifest that gives an agent a state
//! folder keeps its screens under that; a person's terminal keeps the account's.

#[path = "../src/test_dir.rs"]
mod test_dir;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use olo_armada_proto::{AgentManifest, AuthLevel, CallerContext, CliKind, Request, ResponseData, RpcEnvelope, RpcReply, UserIdentity};

struct Daemon {
    child: Child,
    dir: test_dir::TestDir,
    home: PathBuf,
    state: PathBuf,
    sock: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    /// A daemon on a state of its own, with `XDG_STATE_HOME` set to `state_home` where given,
    /// `bin/oa` on its agents' PATH, and a stand-in for Olo's `olo-screen` where Agent Screens
    /// put it, which lists one screen, `shot`, and says in `tool.log` what it was run with.
    fn start(name: &str, state_home: Option<&str>) -> Daemon {
        use std::os::unix::fs::DirBuilderExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = test_dir::TestDir::new(name);
        let home = dir.join("h");
        let state = dir.join("s");
        let runtime = dir.join("rt");
        let tools = home.join(".local/share/olo/desktop/bin");
        for d in [&home, &state, &runtime, &dir.join("bin"), &tools] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
        }
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_olo-armadad"), dir.join("bin/oa")).unwrap();
        // Stand-in for Olo's `olo-screen` (contains `OLO_SCREENS_STATE` so the daemon treats
        // it as supporting per-agent screen isolation):
        // - In the account's runtime (`rt`), reports stopped `shot` and stopped `account-only`.
        // - In a personal terminal's run (no `OLO_SCREENS_STATE`, no manifest `XDG_STATE_HOME`),
        //   reports `shot` running and `account-only` stopped.
        // - In an agent's own folder (`OLO_SCREENS_STATE` or manifest `XDG_STATE_HOME`), reports
        //   that agent's stopped `shot`.
        let tool = format!(
            "#!/bin/sh\necho \"RUN=$XDG_RUNTIME_DIR S=${{OLO_SCREENS_STATE-unset}}\" >> {}\nif [ \"$1\" = list ]; then\n  if [ \"$XDG_RUNTIME_DIR\" = \"{}\" ]; then\n    echo '[{{\"name\":\"shot\",\"state\":\"stopped\"}},{{\"name\":\"account-only\",\"state\":\"stopped\"}}]'\n  elif [ -z \"${{OLO_SCREENS_STATE:-}}\" ] && [ -z \"${{XDG_STATE_HOME:-}}\" ]; then\n    echo '[{{\"name\":\"shot\",\"state\":\"running\"}},{{\"name\":\"account-only\",\"state\":\"stopped\"}}]'\n  else\n    echo '[{{\"name\":\"shot\",\"state\":\"stopped\"}}]'\n  fi\nfi\n",
            dir.join("tool.log").display(),
            runtime.display(),
        );
        std::fs::write(tools.join("olo-screen"), tool).unwrap();
        std::fs::set_permissions(tools.join("olo-screen"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = state.join("armadad.sock");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_olo-armadad"));
        cmd.arg("daemon")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("USER", "olo-test")
            .env("OLO_ARMADA_STATE_DIR", &state)
            .env("OLO_ARMADA_SOCK", &sock)
            .env("XDG_RUNTIME_DIR", &runtime);
        if let Some(state_home) = state_home {
            cmd.env("XDG_STATE_HOME", dir.join(state_home));
        }
        let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let daemon = Daemon { child, dir, home, state, sock };
        let by = Instant::now() + Duration::from_secs(30);
        while daemon.ask(Request::DaemonStatus).is_none_or(|r| !r.ok) {
            assert!(Instant::now() < by, "the daemon never answered");
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    /// `request` asked on the people's socket, as `oa` asks it.
    fn ask(&self, request: Request) -> Option<RpcReply> {
        let user = UserIdentity { handle: "olo-test".into(), email: String::new(), display_name: "olo-test".into(), auth_level: AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } } };
        olo_armadad::server::unix_rpc(&self.sock, &RpcEnvelope { id: 1, caller: CallerContext { user: Some(user), ..Default::default() }, request }).ok()
    }

    /// Command agent `handle` of tree `t` started (a person's terminal where `terminal`), with
    /// `env` in its manifest, saying in `HANDLE.env` what it was given, then `then`.
    fn run(&self, handle: &str, env: &[(&str, String)], terminal: bool, then: &str) {
        // (In project `t`, made with the first: every agent is in a project. Asked again, its
        // name is taken, and it is there.)
        let _ = self.ask(Request::ProjectCreate { name: "t".into(), root_cwd: self.dir.to_string_lossy().into_owned(), make_folder: false, accent: None });
        let mut m = AgentManifest::minimal("t", handle, CliKind::Command, self.dir.to_str().unwrap());
        m.flags = vec!["/bin/sh".into(), "-c".into(), format!("{}; {then}; sleep 600", says(&self.dir.join(format!("{handle}.env"))))];
        m.env.insert("PATH".into(), format!("{}:/usr/bin:/bin", self.dir.join("bin").display()));
        for (k, v) in env {
            m.env.insert((*k).into(), v.clone());
        }
        if terminal {
            m.role = Some(olo_armada_proto::TERMINAL_ROLE.into());
        }
        let made = self.ask(Request::AgentUpsert { manifest: m, start_now: true }).expect("the daemon answers");
        assert!(made.ok, "{handle} didn't start: {:?}", made.error);
    }

    /// What a run said it was given in `name`: its state folder, its screens', the state
    /// folder that is for, and its runtime folder.
    fn given(&self, name: &str) -> [String; 4] {
        let file = self.dir.join(name);
        let by = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(text) = std::fs::read_to_string(&file)
                && text.ends_with("end\n")
            {
                let mut lines = text.lines().map(str::to_owned);
                return std::array::from_fn(|_| lines.next().unwrap_or_default());
            }
            assert!(Instant::now() < by, "{name} was never written");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Agent `handle`'s own folder in the daemon's state.
    fn agents_folder(&self, handle: &str) -> PathBuf {
        let Some(ResponseData::Agents(agents)) = self.ask(Request::AgentList { tree_id: Some("t".into()), tag: None, include_screens: false }).and_then(|r| r.data) else { panic!("no agents") };
        let agent = agents.into_iter().find(|a| a.handle == handle).unwrap_or_else(|| panic!("no agent {handle}"));
        self.state.join("agents").join(agent.agent_id)
    }
}

/// A script that writes what its process was given to `file`, a line each.
fn says(file: &Path) -> String {
    format!(
        "printf '%s\\n' \"${{XDG_STATE_HOME-unset}}\" \"${{OLO_SCREENS_STATE-unset}}\" \"${{OLO_SCREENS_STATE_FOR-unset}}\" \"$XDG_RUNTIME_DIR\" end > {}",
        file.display()
    )
}

#[test]
fn agent_show_resolves_a_reference_and_an_id_with_the_same_access() {
    const HANG_GUARD: Duration = Duration::from_secs(60);
    let daemon = Daemon::start("agent-reference", None);
    for project in ["t", "other"] {
        let reply = daemon.ask(Request::ProjectCreate { name: project.into(), root_cwd: daemon.dir.to_string_lossy().into_owned(), make_folder: false, accent: None }).unwrap();
        assert!(reply.ok, "{reply:?}");
    }
    let add = |project: &str| {
        let manifest = AgentManifest::minimal(project, "builder-8", CliKind::Claude, daemon.dir.to_str().unwrap());
        let reply = daemon.ask(Request::AgentUpsert { manifest, start_now: false }).unwrap();
        let Some(ResponseData::Agent(agent)) = reply.data else { panic!("no agent: {:?}", reply.error) };
        agent.agent_id
    };
    let (id, other) = (add("t"), add("other"));
    let show = |target: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_oa"))
            .args(["agent", "show", "--json"])
            .args(target)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &daemon.home)
            .env("USER", "dana")
            .env("XDG_RUNTIME_DIR", daemon.dir.join("rt"))
            .env("OLO_ARMADA_STATE_DIR", &daemon.state)
            .env("OLO_ARMADA_SOCK", &daemon.sock)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (output.status.code(), output.stdout, String::from_utf8_lossy(&output.stderr).into_owned())
    };
    let json_show = |target: &[&str]| {
        let (code, stdout, stderr) = show(target);
        let reply: RpcReply = serde_json::from_slice(&stdout).unwrap_or_else(|why| panic!("{target:?}: {why} ({code:?}, {stderr})"));
        (code, reply)
    };
    let mut failures = Vec::new();
    let uppercase_id = id.to_ascii_uppercase();
    for target in [&["t", "builder-8"][..], &["t/builder-8"], &[id.as_str()], &[uppercase_id.as_str()]] {
        let (code, reply) = json_show(target);
        if code != Some(0) || !matches!(reply.data, Some(ResponseData::Agent(agent)) if agent.agent_id == id) {
            failures.push(format!("{target:?} did not show the same agent"));
        }
    }
    let (code, _, stderr) = show(&["t/builder-8 (project “Test”, Claude Code, ID example). oa agent show t/builder-8"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("Give TREE/HANDLE or the ID by itself."));
    let (code, stdout, stderr) = show(&["olo"]);
    if code != Some(2) || !stdout.is_empty() || !stderr.contains("usage: oa agent show TREE HANDLE, TREE/HANDLE or ID") {
        failures.push(format!("one word without a UUID should print usage and exit 2; got {code:?}, {stderr:?}"));
    }

    let pruned = daemon.ask(Request::AgentPrune { tree_id: "t".into(), handle: "builder-8".into(), agent_id: Some(id.clone()) }).unwrap();
    assert!(pruned.ok, "{pruned:?}");
    let replacement = add("t");
    assert_ne!(replacement, id);
    let (code, gone) = json_show(&[id.as_str()]);
    assert_eq!(code, Some(1));
    assert_eq!(gone.error_code.as_deref(), Some("not_found"));
    if !matches!(json_show(&["t/builder-8"]).1.data, Some(ResponseData::Agent(agent)) if agent.agent_id == replacement) {
        failures.push("the slash form didn't find the replacement record".into());
    }

    let result = daemon.dir.join("reference-access");
    daemon.run(
        "reader",
        &[],
        false,
        &format!(
            "oa agent show other builder-8 --json > {0}/old.json; oa agent show other/builder-8 --json > {0}/slash.json; oa agent show {1} --json > {0}/id.json; printf done > {2}",
            daemon.dir.display(),
            other,
            result.display()
        ),
    );
    let deadline = Instant::now() + HANG_GUARD;
    while !result.exists() {
        assert!(Instant::now() < deadline, "the stand-in's reference lookups never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    let read = |file: &str| serde_json::from_slice::<RpcReply>(&std::fs::read(daemon.dir.join(file)).unwrap()).unwrap();
    let (old, slash, by_id) = (read("old.json"), read("slash.json"), read("id.json"));
    assert!(!old.ok && old.error.is_some());
    if (slash.error_code, slash.error) != (old.error_code, old.error) {
        failures.push("the slash form did not preserve the access refusal".into());
    }
    assert_eq!(by_id.error_code.as_deref(), Some("not_found"), "an ID in another project isn't visible");
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn an_agents_screens_keep_theirs_in_its_own_folder_and_the_rest_of_its_state_is_the_accounts() {
    let daemon = Daemon::start("unset", None);
    let d = daemon.dir.clone();
    // Two agents, a job of the first's, one whose manifest names a state folder, and a
    // person's terminal.
    daemon.run("a", &[], false, &format!("oa job run t envs -- sh -c {} > /dev/null", shell_quoted(&says(&d.join("a-job.env")))));
    daemon.run("b", &[], false, "true");
    daemon.run("c", &[("XDG_STATE_HOME", d.join("c-state").display().to_string())], false, "true");
    daemon.run("term", &[], true, "true");
    let own = |handle: &str| daemon.agents_folder(handle).join("xdg-state/olo/screens").display().to_string();
    let [a_state, a_screens, a_for, a_run] = daemon.given("a.env");
    let [b_state, b_screens, b_for, b_run] = daemon.given("b.env");
    let [job_state, job_screens, job_for, _] = daemon.given("a-job.env");
    let [c_state, c_screens, _, c_run] = daemon.given("c.env");
    let [term_state, term_screens, _, term_run] = daemon.given("term.env");
    // (Where the daemon has no state folder of its own, nor has a run.)
    assert_eq!([a_state.as_str(), b_state.as_str(), job_state.as_str(), term_state.as_str()], ["unset"; 4], "a run was given a state folder the daemon hasn't");
    assert_eq!([a_for.as_str(), b_for.as_str(), job_for.as_str()], ["unset"; 3]);
    // (Each agent's screens in its own folder, its job's with it: two, of one name.)
    assert_eq!(a_screens, own("a"));
    assert_eq!(b_screens, own("b"));
    assert_ne!(a_screens, b_screens);
    assert_eq!(job_screens, a_screens, "a job of a's keeps its screens elsewhere than a");
    // (The manifest's state folder, the screens' under it; a person's terminal, the account's.)
    assert_eq!((c_state.as_str(), c_screens.as_str()), (d.join("c-state").to_str().unwrap(), "unset"));
    assert_eq!(term_screens, "unset");

    // The daemon lists each one's screen `shot` with the folder its run finds it in, as it
    // asked Olo's `olo-screen` in that run, which was given the same. For a person's terminal
    // sharing the account's folder, its running `shot` is listed once under `term`, and every
    // other stopped screen in the account's folder (`account-only`) is listed once as unowned
    // ("Not in a project"), never under `term` or an agent.
    let by = Instant::now() + Duration::from_secs(30);
    let (screens, listed) = loop {
        let Some(ResponseData::Screens(screens)) = daemon.ask(Request::ScreenList).and_then(|r| r.data) else { panic!("no screens") };
        let of = |handle: &str| screens.iter().find(|s| s.assigned_agent.as_deref() == Some(handle) && s.screen_id.starts_with("shot@")).and_then(|s| s.screens_state.clone());
        let listed = ["a", "b", "c", "term"].map(of);
        if listed.iter().all(Option::is_some) || Instant::now() > by {
            break (screens, listed);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let accounts = daemon.home.join(".local/state/olo/screens").display().to_string();
    let expected = [a_screens.clone(), b_screens.clone(), d.join("c-state/olo/screens").display().to_string(), accounts.clone()];
    assert_eq!(listed, expected.clone().map(Some), "the daemon lists the screens elsewhere than their runs find them");
    let account_shots: Vec<_> = screens
        .iter()
        .filter(|s| s.name == "shot" && (s.screens_state.is_none() || s.screens_state.as_deref() == Some(accounts.as_str())))
        .collect();
    assert_eq!(account_shots.len(), 1, "account screen `shot` running in `term` must be listed once, not duplicated: {account_shots:?}");
    assert_eq!(account_shots[0].assigned_agent.as_deref(), Some("term"));
    assert!(account_shots[0].running, "term's `shot` should be listed as running: {:?}", account_shots[0]);
    let account_only: Vec<_> = screens.iter().filter(|s| s.name == "account-only").collect();
    assert_eq!(account_only.len(), 1, "stopped account screen `account-only` must be listed once as no one's: {account_only:?}");
    assert_eq!(account_only[0].assigned_agent, None);
    assert_eq!(account_only[0].tree_id, None);
    assert!(!account_only[0].running);
    assert_eq!(account_only[0].screens_state, None);
    let log = std::fs::read_to_string(d.join("tool.log")).unwrap_or_default();
    for (run, screens) in [(&a_run, &a_screens), (&b_run, &b_screens), (&c_run, &"unset".to_owned()), (&term_run, &"unset".to_owned())] {
        assert!(log.lines().any(|l| l == format!("RUN={run} S={screens}")), "olo-screen was run in {run} with other screens' state than its run's {screens}:\n{log}");
    }
    drop(daemon);

    // A daemon with a state folder of its own gives it to its runs, and says it is the one
    // their screens' folder is for.
    let daemon = Daemon::start("set", Some("daemons-state"));
    daemon.run("a", &[], false, "true");
    let [state, screens, given_for, _] = daemon.given("a.env");
    let daemons = daemon.dir.join("daemons-state").display().to_string();
    assert_eq!((state.as_str(), given_for.as_str()), (daemons.as_str(), daemons.as_str()));
    assert_eq!(screens, daemon.agents_folder("a").join("xdg-state/olo/screens").display().to_string());
}

/// `text` quoted for `sh`.
fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
