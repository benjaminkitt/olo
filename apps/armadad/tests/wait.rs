//! `oa wait` on a daemon of its own (ARMADA-HOST-5), as a lead's shell runs it: two agents
//! of a stand-in for Claude Code, each of whose turns ends with words its transcript gives.
//! A turn's end is given once, with its words whole where the record keeps them cut; two
//! ending together both; nothing new times out with `timeout(1)`'s code; what was given is
//! remembered across the daemon's restart, and what wasn't is given after it; and a wait
//! whose `oa` is killed (a harness's tool timing out) is held no longer.

#[path = "../src/test_dir.rs"]
mod test_dir;

use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use olo_armada_proto::{AgentManifest, AuthLevel, CallerContext, CliKind, Request, ResponseData, RpcEnvelope, RpcReply, UserIdentity, Waited};

/// A stand-in for Claude Code: its prompt drawn, and for each file `turn-N` that appears in
/// its folder, a turn: working a moment, the file's lines added to its transcript, then its
/// prompt again.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
sid=""
while [ $# -gt 0 ]; do case "$1" in --session-id|--resume) sid="$2"; shift;; esac; shift; done
key=$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
t="$HOME/.claude/projects/$key/$sid.jsonl"
mkdir -p "$(dirname "$t")"
idle() { printf '\033[2J\033[H● Ready.\r\n\r\n────────────────────────────────────────\r\n❯ \r\n────────────────────────────────────────\r\n  ? for shortcuts\r\n'; }
idle
n=0
while :; do
  while [ ! -f "$PWD/turn-$n" ]; do sleep 0.1; done
  printf '\033[2J\033[H✶ Thinking… (2s · esc to interrupt)\r\n'
  sleep 1.5
  cat "$PWD/turn-$n" >> "$t"
  idle
  n=$((n+1))
done
"#;

struct Daemon {
    child: Child,
    dir: test_dir::TestDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for handle in ["a", "b"] {
            let _ = self.ask(Request::AgentStop { tree_id: "t".into(), handle: handle.into(), tree_subtree: false });
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    /// A daemon on a state of its own, the stand-in its agents' `claude`.
    fn start() -> Daemon {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let dir = test_dir::TestDir::new("wait");
        for d in ["home", "state", "rt", "bin", "a", "b"] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_olo-armadad"), dir.join("bin/oa")).unwrap();
        std::fs::write(dir.join("bin/claude"), FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(dir.join("bin/claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut daemon = Daemon { child: Command::new("/bin/true").spawn().unwrap(), dir };
        daemon.restart();
        // (In project `t`: every agent is in one, ARMADA-HOST-12.)
        let root_cwd = daemon.dir.join("home").to_string_lossy().into_owned();
        assert!(daemon.ask(Request::ProjectCreate { name: "t".into(), root_cwd, make_folder: false, accent: None }).is_some_and(|r| r.ok), "project t wasn't made");
        daemon
    }

    /// The daemon (again, on the same state where it ran).
    fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_olo-armadad"));
        self.env(cmd.arg("daemon"));
        self.child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let by = Instant::now() + Duration::from_secs(30);
        while self.ask(Request::DaemonStatus).is_none_or(|r| !r.ok) {
            assert!(Instant::now() < by, "the daemon never answered");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `cmd` given this daemon's world, and nothing of the account's.
    fn env<'c>(&self, cmd: &'c mut Command) -> &'c mut Command {
        cmd.env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.dir.join("bin").display()))
            .env("HOME", self.dir.join("home"))
            .env("USER", "olo-test")
            .env("OLO_ARMADA_STATE_DIR", self.dir.join("state"))
            .env("OLO_ARMADA_SOCK", self.dir.join("state/armadad.sock"))
            .env("XDG_RUNTIME_DIR", self.dir.join("rt"))
    }

    fn ask(&self, request: Request) -> Option<RpcReply> {
        let user = UserIdentity { handle: "olo-test".into(), email: String::new(), display_name: "olo-test".into(), auth_level: AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } } };
        olo_armadad::server::unix_rpc(&self.dir.join("state/armadad.sock"), &RpcEnvelope { id: 1, caller: CallerContext { user: Some(user), ..Default::default() }, request }).ok()
    }

    /// `oa ARGS`, as a person's shell runs it.
    fn oa(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.dir.join("bin/oa"));
        self.env(cmd.args(args));
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd
    }

    /// `oa wait t ARGS --json`: its exit code, and what it gave.
    fn wait(&self, args: &[&str]) -> (i32, Waited) {
        let out = self.oa(&[&["wait", "t"], args, &["--json"]].concat()).output().unwrap();
        (out.status.code().unwrap_or(-1), waited_of(&out))
    }

    /// Agent `handle`'s turn `n`, ending with `words` after `earlier` lines of its transcript.
    fn turn(&self, handle: &str, n: usize, earlier: &[String], words: &str) {
        let entry = |text: &str, stop: &str| serde_json::json!({ "type": "assistant", "message": { "role": "assistant", "stop_reason": stop, "content": [{ "type": "text", "text": text }] } }).to_string();
        let mut lines: Vec<String> = earlier.iter().map(|text| entry(text, "tool_use")).collect();
        lines.push(entry(words, "end_turn"));
        let part = self.dir.join(handle).join("turn.part");
        std::fs::write(&part, lines.join("\n") + "\n").unwrap();
        std::fs::rename(&part, self.dir.join(handle).join(format!("turn-{n}"))).unwrap();
    }

    fn state_of(&self, handle: &str) -> String {
        let Some(ResponseData::Agents(agents)) = self.ask(Request::AgentList { tree_id: Some("t".into()), tag: None, include_screens: false }).and_then(|r| r.data) else { return String::new() };
        agents.into_iter().find(|a| a.handle == handle).map(|a| a.state.short_label().to_owned()).unwrap_or_default()
    }

    /// What `oa status` says of the waits held.
    fn held(&self) -> String {
        let out = self.oa(&["status"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().find(|l| l.contains("waits held")).unwrap_or_default().trim().to_owned()
    }
}

fn waited_of(out: &Output) -> Waited {
    let reply: RpcReply = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
    match reply.data {
        Some(ResponseData::Waited(waited)) => waited,
        other => panic!("{other:?} {:?}", reply.error),
    }
}

/// `held`, an `oa wait` just started, held by the daemon; where it was answered at once
/// instead, what it gave is said.
fn until_held(daemon: &Daemon, held: &mut Child) {
    let by = Instant::now() + Duration::from_secs(10);
    while daemon.held() != "waits held: 1 (oa wait)" {
        if let Ok(Some(code)) = held.try_wait() {
            let mut said = String::new();
            if let Some(mut out) = held.stdout.take() {
                let _ = std::io::Read::read_to_string(&mut out, &mut said);
            }
            if let Some(mut err) = held.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut err, &mut said);
            }
            panic!("the wait was answered at once ({code}), not held: {said}");
        }
        assert!(Instant::now() < by, "the wait held: not within 10 s");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn until(what: &str, secs: u64, done: &dyn Fn() -> bool) {
    let by = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < by, "{what}: not within {secs} s");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Who said what, of the words the test gave its agents (none of what they said as they
/// started).
fn said(waited: &Waited) -> Vec<(String, String)> {
    waited.happenings.iter().filter_map(|h| Some((h.handle.clone(), h.words.clone().filter(|w| w.starts_with("Turn"))?))).collect()
}

#[test]
fn oa_only_offers_answer_for_an_ordinary_question() {
    let daemon = Daemon::start();
    std::fs::write(daemon.dir.join("bin/claude"), "#!/bin/sh\ncat \"$PWD/question\"\nexec cat >/dev/null\n").unwrap();
    let menu = "● Done.\n\n❯ /model\n\n────────────────────────────────────────\n  Select model\n\n  ❯ 1. Default (recommended)\n    2. Haiku 5.5\n\n  Enter to confirm · Esc to cancel\n";
    let warning = "WARNING: Claude Code running in Bypass Permissions mode\n\n  ❯ No, exit\n    Yes, I accept\n\n  Enter to confirm · Esc to cancel\n";
    for (handle, screen, personal) in [("a", menu, false), ("b", warning, true)] {
        let folder = daemon.dir.join(handle);
        std::fs::write(folder.join("question"), screen).unwrap();
        let manifest = AgentManifest::minimal("t", handle, CliKind::Claude, folder.to_str().unwrap());
        assert!(daemon.ask(Request::AgentUpsert { manifest, start_now: true }).unwrap().ok);
        let (code, waited) = daemon.wait(&[handle, "--for", "asking", "--timeout", "30"]);
        assert_eq!(code, 0, "{waited:?}");
        let question = waited.happenings[0].question.as_ref().expect("a question in oa wait --json");
        assert_eq!(question.dialog.is_some(), personal);
        let last = daemon.oa(&["last", "t", handle]).output().unwrap();
        let text = String::from_utf8(last.stdout).unwrap();
        assert!(last.status.success() && text.contains(&question.prompt), "{text}");
        assert_eq!(text.contains(&format!("oa answer t {handle} {}", question.question_id)), !personal, "{text}");
    }
}

#[test]
fn oa_wait_gives_each_turns_end_once_with_its_words_whole() {
    let mut daemon = Daemon::start();
    for handle in ["a", "b"] {
        let m = AgentManifest::minimal("t", handle, CliKind::Claude, daemon.dir.join(handle).to_str().unwrap());
        let made = daemon.ask(Request::AgentUpsert { manifest: m, start_now: true }).expect("the daemon answers");
        assert!(made.ok, "{handle} didn't start: {:?}", made.error);
    }
    until("both at their prompts", 60, &|| daemon.state_of("a") == "idle" && daemon.state_of("b") == "idle");
    // (What stands as they start given, till nothing more comes: their first prompts' ends
    // are told once their words have been waited for, `TURN_WORDS_WAIT`.)
    let mut quiet = false;
    for _ in 0..6 {
        if daemon.wait(&["a", "b", "--timeout", "5"]).0 == 124 {
            quiet = true;
            break;
        }
    }
    assert!(quiet, "their starts never went quiet");

    // Its last words, 10,000 characters after 2 MiB of its transcript, given whole: its
    // record keeps their first 4096.
    // (Ending in a word: a turn's words are given trimmed, as its record's reader reads them.)
    let long = format!("Turn one: {}", "words of a long answer, ".repeat(420))[..10_000].trim_end().to_owned();
    let earlier: Vec<String> = (0..2100).map(|i| format!("step {i}: {}", "x".repeat(1000))).collect();
    let mut held = daemon.oa(&["wait", "t", "a", "b", "--timeout", "60", "--json"]).spawn().unwrap();
    until_held(&daemon, &mut held);
    daemon.turn("a", 0, &earlier, &long);
    let out = held.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let given = waited_of(&out);
    assert_eq!(said(&given), [("a".to_owned(), long.clone())]);
    assert!(!given.happenings[0].words_cut && given.happenings[0].words_from.as_deref() == Some("record"));
    let Some(ResponseData::Agents(agents)) = daemon.ask(Request::AgentList { tree_id: Some("t".into()), tag: None, include_screens: false }).and_then(|r| r.data) else { panic!() };
    let kept = agents.iter().find(|x| x.handle == "a").and_then(|x| x.last_message.clone()).unwrap_or_default();
    assert_eq!(kept.chars().count(), 4096, "its record keeps more than its first 4096 characters: the test shows nothing");
    let last = daemon.oa(&["last", "t", "a"]).output().unwrap();
    assert!(String::from_utf8_lossy(&last.stdout).contains(&long), "oa last: {}", String::from_utf8_lossy(&last.stdout));

    // Two ending together: both given, each once.
    daemon.turn("a", 1, &[], "Turn two of a.");
    daemon.turn("b", 0, &[], "Turn one of b.");
    let mut got = Vec::new();
    let by = Instant::now() + Duration::from_secs(60);
    while got.len() < 2 && Instant::now() < by {
        got.extend(said(&daemon.wait(&["a", "b", "--timeout", "30"]).1));
    }
    got.sort();
    assert_eq!(got, [("a".to_owned(), "Turn two of a.".to_owned()), ("b".to_owned(), "Turn one of b.".to_owned())]);
    let (code, none) = daemon.wait(&["a", "b", "--timeout", "1"]);
    assert_eq!((code, said(&none).len(), none.timed_out), (124, 0, true), "{none:?}");

    // An end not given yet as the daemon restarts is given after it, and none given before.
    daemon.turn("b", 1, &[], "Turn two of b.");
    until("b's second turn told", 30, &|| {
        let Some(ResponseData::Events { events, .. }) = daemon.ask(Request::Watch { tree_id: "t".into(), since: Some(0), role_cursor: None, kinds: vec![olo_armada_proto::EventKind::AgentIdle], timeout_secs: 0, limit: 1000, ack_seq: None, auto_ack: false, handles: vec!["b".into()], full: true }).and_then(|r| r.data) else { return false };
        events.iter().any(|e| e.last_message.as_deref() == Some("Turn two of b."))
    });
    daemon.restart();
    let (code, after) = daemon.wait(&["a", "b", "--for", "turn", "--timeout", "5"]);
    assert_eq!((code, said(&after)), (0, vec![("b".to_owned(), "Turn two of b.".to_owned())]), "{after:?}");

    // `oa` killed as it waits: the wait is held no longer, and nothing was taken. (For a
    // turn's end: `a` lost its terminal as the daemon was killed, an exit a wait of any kind
    // is given at once, whenever the new daemon tells it.)
    let mut killed = daemon.oa(&["wait", "t", "a", "--for", "turn", "--timeout", "600"]).spawn().unwrap();
    until_held(&daemon, &mut killed);
    killed.kill().unwrap();
    let _ = killed.wait();
    until("the wait let go", 10, &|| daemon.held() == "waits held: 0 (oa wait)");
}
