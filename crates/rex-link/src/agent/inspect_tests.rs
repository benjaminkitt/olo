//! Process trees for agent inspect. Each script runs under Bash with the
//! argument list the agent or its helper would give the host.

use super::*;
use std::io::{BufRead as _, BufReader};
use std::os::fd::OwnedFd;
use std::os::unix::{net::UnixStream, process::CommandExt as _};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Tree {
    root: Child,
    ready: BufReader<UnixStream>,
    home: PathBuf,
}

impl Tree {
    fn start(home: &Path, name: &str, script: &str, body: &str) -> Self {
        let path = home.join(script);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("exec 3<&0\n{body}\nwait\n")).unwrap();
        let (reader, writer) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let root = Command::new("/bin/bash")
            .arg0(name)
            .arg(path)
            .env_clear()
            .env("HOME", home)
            .env("CODEX_HOME", home.join("agent files"))
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(OwnedFd::from(writer))
            .process_group(0)
            .spawn()
            .unwrap();
        Self { root, ready: BufReader::new(reader), home: home.to_owned() }
    }

    fn ready_pid(&mut self) -> i32 {
        let mut line = String::new();
        self.ready.read_line(&mut line).expect("waiting for the agent's child");
        line.trim().parse().expect("child did not report its PID")
    }

    fn item(&self, cli: &str) -> InspectItemRequest {
        InspectItemRequest {
            id: "worker".into(),
            cli: cli.into(),
            shell_pid: self.root.id() as i32,
            exited: false,
            cwd: self.home.display().to_string(),
            known_session_id: None,
            known_transcript: None,
            started_at: 0,
        }
    }

    fn places(&self) -> Places {
        Places { home: self.home.clone(), claude: self.home.join(".claude"), codex: self.home.join("agent files") }
    }

    fn inspect(&self, cli: &str) -> InspectItemResult {
        inspect_items_with(&[self.item(cli)], self.places(), read_transcript).pop().unwrap()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if matches!(self.root.try_wait(), Ok(Some(_))) {
            return;
        }
        // SAFETY: this test started the group and has not reaped its leader.
        unsafe { libc::kill(-(self.root.id() as i32), libc::SIGKILL) };
        let _ = self.root.wait();
    }
}

const READY: &str = "echo $BASHPID; read -r -t 30 line";

#[test]
fn a_clis_own_helper_is_not_the_agents_run() {
    let (_fixture, dir) = crate::scratch::new("inspect-tasks");
    let tasks = [("python3", "test-codex-code-mode-host.py"), ("/work/.codex/packages/run-tests", "check"), ("node", "mcp-server-tests/verify.js"), ("node", "verify.js")];
    let helpers = [
        ("olo-rex-link-0123456789abcdef-x86_64", "watch"),
        ("$CODEX_HOME/packages/standalone/bin/later-helper", "serve"),
        ("node", "node_modules/@modelcontextprotocol/server-filesystem/dist/index.js"),
        ("node", "node_modules/mcp-server/index.js"),
        ("rust-analyzer", "check"),
        ("codex-code-mode-host", "listen"),
    ];
    let mut body = String::new();
    for (program, script) in tasks.iter().chain(&helpers) {
        let path = dir.join(script);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, READY).unwrap();
        let arg = if *script == "verify.js" { "rust-analyzer" } else { "" };
        body.push_str(&format!("(exec -a \"{program}\" /bin/bash --norc \"$HOME/{script}\" {arg}) <&3 &\n"));
    }
    let mut tree = Tree::start(&dir, "codex", "launcher", &body);
    for _ in 0..tasks.len() + helpers.len() {
        tree.ready_pid();
    }
    let result = tree.inspect("codex");
    let commands: Vec<_> = result.background_shells.iter().map(|s| s.cmd.as_str()).collect();
    assert_eq!(commands.len(), tasks.len(), "{commands:?}");
    for (program, script) in tasks {
        let expected = format!("{program} --norc {}", dir.join(script).display());
        assert!(commands.iter().any(|cmd| cmd.starts_with(&expected)), "{commands:?}");
    }
    assert_eq!(result.waiting_on, Some("own_run"));
}

#[test]
fn a_launcher_and_its_cli_can_use_the_same_interpreter() {
    let (_fixture, dir) = crate::scratch::new("inspect-launcher");
    let package = "node_modules/@anthropic-ai/claude-code";
    std::fs::create_dir_all(dir.join(package)).unwrap();
    std::fs::write(dir.join(package).join("cli.js"), READY).unwrap();
    let mut tree = Tree::start(&dir, "node", &format!("{package}/launcher.js"), &format!("(exec -a node /bin/bash {package}/cli.js) <&3 &"));
    let cli = tree.ready_pid();
    assert_eq!(tree.inspect("claude").pid, Some(cli));
}

#[test]
fn a_nested_agent_cannot_lend_its_session_to_the_parent() {
    let (_fixture, dir) = crate::scratch::new("inspect-nested");
    let outer = "11111111-2222-3333-4444-555555555555";
    let inner = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let presence = dir.join(".gemini/antigravity-cli/presence");
    std::fs::create_dir_all(&presence).unwrap();
    File::create(presence.join(format!("{outer}.lock"))).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    std::fs::write(dir.join("child"), READY).unwrap();
    let mut tree = Tree::start(&dir, "agy", "launcher", &format!("cd .gemini/antigravity-cli/presence\nexec 8< {outer}.lock\n(exec -a agy /bin/bash \"$HOME/child\") 8> {inner}.lock <&3 &"));
    tree.ready_pid();
    let result = tree.inspect("agy");
    assert_eq!(result.pid, Some(tree.root.id() as i32));
    assert_eq!(result.cli_session_id.as_deref(), Some(outer));
}

#[test]
fn an_exited_agent_keeps_its_recorded_session() {
    let (_fixture, dir) = crate::scratch::new("inspect-exited");
    let old = "11111111-2222-3333-4444-555555555555";
    let new = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let presence = dir.join(".gemini/antigravity-cli/presence");
    std::fs::create_dir_all(&presence).unwrap();
    let mut replacement = Tree::start(&dir, "agy", "launcher", &format!("exec 8> .gemini/antigravity-cli/presence/{new}.lock\n{READY}"));
    let request = serde_json::from_value(json!({
        "id": "old", "cli": "agy", "exited": true, "shell_pid": replacement.ready_pid(), "known_session_id": old,
    }))
    .unwrap();
    let result = inspect_items_with(&[request], replacement.places(), read_transcript).pop().unwrap();
    assert_eq!(result.cli_session_id.as_deref(), Some(old));
    assert!(!result.alive && result.pid.is_none());
}

#[test]
fn an_agent_that_exits_during_inspection_is_no_longer_alive() {
    let (_fixture, dir) = crate::scratch::new("inspect-exit");
    let mut tree = Tree::start(&dir, "agy", "launcher", READY);
    let pid = tree.ready_pid();
    assert_eq!(tree.inspect("agy").pid, Some(pid));
    let result = inspect_items_with(&[tree.item("agy")], tree.places(), |cli, path| {
        tree.root.kill().unwrap();
        tree.root.wait().unwrap();
        read_transcript(cli, path)
    })
    .pop()
    .unwrap();
    assert!(!result.alive && result.pid.is_none() && result.waiting_on.is_none(), "{result:?}");
}

/// Claude starts a shell and appends its final answer during the
/// transcript read. Status must include both in the same reply.
#[test]
fn a_background_shell_spawned_before_transcript_end_is_never_missed() {
    let (_fixture, dir) = crate::scratch::new("inspect-bg-race");
    let mut tree = Tree::start(
        &dir,
        "claude",
        "launcher",
        r#"echo $BASHPID
read -r -t 20 start || exit 1
/bin/bash -c 'source /dev/null; echo "$BASHPID"; read -r -t 20 line <&3' &
/bin/bash -c "source /dev/null && eval 'echo \$BASHPID; echo \$BASHPID >&4; read -r -t 20 line' <&3 && pwd -P >| /dev/null" 4>&1 >"$HOME/task.output"
"#,
    );
    let mut item = tree.item("claude");
    assert_eq!(tree.ready_pid(), item.shell_pid);
    let tx = dir.join("transcript.jsonl");
    std::fs::write(&tx, "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Start the wait.\"}}\n").unwrap();
    item.known_transcript = Some(tx.display().to_string());
    let output = dir.join("task.output");
    let mut shell = None;
    let rows = inspect_items_with(std::slice::from_ref(&item), tree.places(), |cli, path| {
        writeln!(tree.root.stdin.as_mut().unwrap(), "go").unwrap();
        // The CLI helper and the task can start in either order. Both
        // announce themselves, but only the task writes to the file.
        let ready = [tree.ready_pid(), tree.ready_pid()];
        let task = std::fs::read_to_string(&output).unwrap().trim().parse::<i32>().unwrap();
        assert!(ready.contains(&task));
        shell = Some(task);
        let mut f = OpenOptions::new().append(true).open(&tx).unwrap();
        writeln!(f, "{{\"type\":\"assistant\",\"message\":{{\"id\":\"m1\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"Waiting\"}}]}}}}").unwrap();
        read_transcript(cli, path)
    });
    let r = &rows[0];
    assert_eq!(r.transcript_state, "done");
    assert_eq!(r.last_message.as_deref(), Some("Waiting"));
    assert_eq!(r.background_shells.len(), 1, "{r:?}");
    assert_eq!(Some(r.background_shells[0].pid), shell);
    let task = &r.background_shells[0];
    assert_eq!(task.cmd, "echo $BASHPID; echo $BASHPID >&4; read -r -t 20 line");
    assert_eq!(task.kind, "task");
    assert_eq!(task.output.as_deref().map(Path::new), Some(output.as_path()));
    let wrote = output.metadata().unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap();
    assert_eq!(task.last_wrote_ms, Some(wrote.as_millis() as u64));
    assert_eq!(r.waiting_on, Some("own_run"));

    // Both reads of the children files missed the shell. The separate
    // process records still name its parent, unless that PID was reused.
    let parent = crate::procs::proc_stat_of(item.shell_pid).unwrap();
    let child = crate::procs::proc_stat_of(shell.unwrap()).unwrap();
    let missed = |start_ticks| {
        inspect_processes(std::slice::from_ref(&item), tree.places(), read_transcript, |_| Some(vec![parent.clone()]), || vec![Proc { start_ticks, ..parent.clone() }, child.clone()], true)
            .pop()
            .unwrap()
    };
    let found = missed(parent.start_ticks);
    assert_eq!(found.waiting_on, Some("own_run"), "status lost a running shell: {found:?}");
    assert_eq!(found.background_shells[0].pid, child.pid);
    let replaced = missed(parent.start_ticks + 1);
    assert!(!replaced.alive && replaced.background_shells.is_empty() && replaced.waiting_on.is_none(), "{replaced:?}");
}
