//! The conversation an agent is in, followed as its harness changes it (ARMADA-HOST-20): a
//! real daemon on a state of its own, a Claude Code agent whose program is a fake (never the
//! real one) that says what Claude Code says through the daemon's real hook
//! (`olo-armadad hook claude`, on the agent's own socket), and Claude Code's records as it
//! keeps them. Its `/clear` is followed and its restart resumes where it is; a nested
//! `claude` the agent runs is never its conversation; what can't be proven is a person's to
//! choose, and its start says how in one step; a resume its harness goes on with under a
//! new id is the one asked for where its record says so, and a mismatch where not; `/clear`s
//! the daemon never heard are followed on the records' own word; Claude Code's `/branch` is
//! followed where its harness says both halves of it, and every other fork is asked; and
//! the `SessionEnd` it says at a stop is refused without a warning in the daemon's log.

#[path = "../src/test_dir.rs"]
mod test_dir;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use olo_armada_proto::activity::{ActivityKind, ActivityState, ActivityTarget};
use olo_armada_proto::{AgentManifest, AgentView, AuthLevel, CallerContext, CliKind, ConversationChange, Request, ResponseData, RpcEnvelope, RpcReply, UserIdentity};
use serde_json::{Value, json};

struct Daemon {
    child: Child,
    dir: test_dir::TestDir,
    sock: PathBuf,
    work: PathBuf,
    project: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for handle in ["a", "lead"] {
            let _ = self.ask(Request::AgentStop { tree_id: "t".into(), handle: handle.into(), tree_subtree: false });
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The fake Claude Code: named `claude` as the real one is (its shell under that name), it
/// says what it was asked for in `argv.log` and reports its start as Claude Code does, the
/// id it goes on with being `start-as`'s where the test put one there (its own socket in
/// `sock`). Then it runs each `do/NN.sh` the test puts down, in order, marking each done:
/// `say JSON` reports through the daemon's hook as Claude Code runs one (`sh -c`, the
/// report on its input). Ended by a stop's SIGTERM, it says `SessionEnd` as Claude Code
/// does, what its hook printed kept whole in `end.out`.
const FAKE: &str = r#"#!/bin/sh
[ -n "$OLO_FAKE_AS" ] || OLO_FAKE_AS=1 exec -a claude /bin/sh "$0" "$@"
D='@DIR@'
HOOK="'@EXE@' hook claude"
say() { printf '%s' "$1" > "$D/say-$$.json"; sh -c "$HOOK" < "$D/say-$$.json" > /dev/null; }
id=; src=startup
while [ $# -gt 0 ]; do
  case "$1" in
    --resume) src=resume; id=$2; shift ;;
    --session-id) id=$2; shift ;;
  esac
  shift
done
printf '%s' "$OLO_ARMADA_SOCK" > "$D/sock"
echo "$src $id" >> "$D/argv.log"
if [ -e "$D/start-as" ]; then id=$(cat "$D/start-as"); rm -f "$D/start-as"; fi
say "{\"hook_event_name\":\"SessionStart\",\"session_id\":\"$id\",\"source\":\"$src\"}"
trap 'printf "%s" "{\"hook_event_name\":\"SessionEnd\",\"session_id\":\"$id\",\"reason\":\"other\"}" > "$D/end.json"; sh -c "$HOOK" < "$D/end.json" > "$D/end.part" 2>&1; mv "$D/end.part" "$D/end.out"; exit 0' TERM
mkdir -p "$D/do"
while [ -d "$D" ]; do
  for f in "$D"/do/*.sh; do
    [ -e "$f" ] || continue
    . "$f"
    mv "$f" "$f.done"
  done
  sleep 0.05
done
"#;

impl Daemon {
    fn start() -> Daemon {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let dir = test_dir::TestDir::new("conversation");
        let home = dir.join("home");
        let (state, runtime, bin, work) = (home.join(".local/state/olo-armada"), dir.join("rt"), home.join(".local/bin"), dir.join("work"));
        for d in [&state, &runtime, &bin, &work, &dir.join("fake/do")] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
        }
        let fake = bin.join("claude");
        std::fs::write(&fake, FAKE.replace("@DIR@", &dir.join("fake").to_string_lossy()).replace("@EXE@", env!("CARGO_BIN_EXE_olo-armadad"))).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let project = home.join(".claude/projects").join(olo_armada_core::harness::claude_project_key(&work.to_string_lossy()));
        std::fs::create_dir_all(&project).unwrap();
        let sock = state.join("armadad.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
            .arg("daemon")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("USER", "olo-test")
            .env("OLO_ARMADA_STATE_DIR", &state)
            .env("OLO_ARMADA_SOCK", &sock)
            .env("XDG_RUNTIME_DIR", &runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap())
            .spawn()
            .unwrap();
        let mut daemon = Daemon { child, dir, sock, work, project };
        let by = Instant::now() + Duration::from_secs(30);
        while daemon.ask(Request::DaemonStatus).is_none_or(|r| !r.ok) {
            assert!(Instant::now() < by, "the daemon never answered");
            assert!(daemon.child.try_wait().unwrap().is_none(), "the daemon ended");
            std::thread::sleep(Duration::from_millis(50));
        }
        // (In project `t`: every agent is in one, ARMADA-HOST-12.)
        assert!(daemon.ask(Request::ProjectCreate { name: "t".into(), root_cwd: daemon.work.to_string_lossy().into_owned(), make_folder: false, accent: None }).is_some_and(|r| r.ok));
        // (Agent `a`, Claude Code in `work`, not started: never Token Manager.)
        let mut lead = AgentManifest::minimal("t", "lead", CliKind::Command, daemon.work.to_string_lossy());
        lead.role = Some("lead".into());
        lead.flags = vec!["/bin/sleep".into(), "600".into()];
        assert!(daemon.ask(Request::AgentUpsert { manifest: lead, start_now: false }).unwrap().ok);
        let mut a = AgentManifest::minimal("t", "a", CliKind::Claude, daemon.work.to_string_lossy());
        a.parent_handle = Some("lead".into());
        a.policy.allow_token_pool = false;
        let made = daemon.ask(Request::AgentUpsert { manifest: a, start_now: false }).unwrap();
        assert!(made.ok, "{:?}", made.error);
        daemon
    }

    /// `request` asked as a person, on the people's socket.
    fn ask(&self, request: Request) -> Option<RpcReply> {
        let user = UserIdentity { handle: "olo-test".into(), email: String::new(), display_name: "olo-test".into(), auth_level: AuthLevel::LocalPeer { uid: unsafe { libc::getuid() } } };
        olo_armadad::server::unix_rpc(&self.sock, &RpcEnvelope { id: 1, caller: CallerContext { user: Some(user), ..Default::default() }, request }).ok()
    }

    fn ok(&self, request: Request) -> RpcReply {
        let reply = self.ask(request).expect("the daemon answers");
        assert!(reply.ok, "{:?}: {:?}", reply.error_code, reply.error);
        reply
    }

    fn agent(&self) -> AgentView {
        let Some(ResponseData::Agents(list)) = self.ok(Request::AgentList { tree_id: Some("t".into()), tag: None, include_screens: false }).data else { panic!("no agents") };
        list.into_iter().find(|a| a.handle == "a").expect("agent a")
    }

    fn until(&self, what: &str, done: impl Fn(&AgentView) -> bool) -> AgentView {
        let by = Instant::now() + Duration::from_secs(30);
        loop {
            let a = self.agent();
            if done(&a) {
                return a;
            }
            assert!(Instant::now() < by, "never {what}: {:?} {:?}", a.state, a.lineage);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The events of tree `t` that are `which`: (summary, payload).
    fn events_where(&self, which: impl Fn(&olo_armada_proto::ArmadaEvent) -> bool) -> Vec<(String, Value)> {
        let watch = Request::Watch { tree_id: "t".into(), since: Some(0), role_cursor: None, kinds: Vec::new(), timeout_secs: 0, limit: 1000, ack_seq: None, auto_ack: false, handles: Vec::new(), full: false };
        let Some(ResponseData::Events { events, .. }) = self.ok(watch).data else { panic!("no events") };
        events.into_iter().filter(|e| which(e)).map(|e| (e.summary, e.payload)).collect()
    }

    /// The events of tree `t` whose payload has `key` true.
    fn events(&self, key: &str) -> Vec<(String, Value)> {
        self.events_where(|e| e.payload.get(key).and_then(Value::as_bool) == Some(true))
    }

    /// Conversation `id` as Claude Code keeps it in the agent's folder's project: begun from
    /// `from` (its id, how) where it says so.
    fn record(&self, id: &str, from: Option<(&str, &str)>, words: &str) {
        let mut text = String::new();
        if let Some((before, via)) = from {
            text.push_str(&format!("{}\n", json!({ "type": "derived-from", "sessions": [{ "id": before, "via": via }] })));
        }
        text.push_str(&format!("{}\n", json!({ "type": "user", "cwd": self.work, "sessionId": id, "message": { "role": "user", "content": words } })));
        std::fs::write(self.project.join(format!("{id}.jsonl")), text).unwrap();
    }

    /// Conversation `id` as Claude Code keeps a `/branch` of `from`: each line carrying
    /// `forkedFrom` (2.1.339, run 1208-190541).
    fn branched(&self, id: &str, from: &str, words: &str) {
        let line = json!({ "type": "user", "cwd": self.work, "sessionId": id, "forkedFrom": { "sessionId": from, "messageUuid": "5e550000-0000-4000-8000-0000000000aa" }, "message": { "role": "user", "content": words } });
        std::fs::write(self.project.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
    }

    /// `script` run by the fake harness, as its own (its next `do/` step), waited for.
    fn harness_does(&self, script: &str) {
        let at = std::fs::read_dir(self.dir.join("fake/do")).unwrap().count();
        let step = self.dir.join(format!("fake/do/{at:03}.sh"));
        let part = self.dir.join(format!("fake/do/{at:03}.part"));
        std::fs::write(&part, script).unwrap();
        std::fs::rename(&part, &step).unwrap();
        let done = step.with_extension("sh.done");
        let by = Instant::now() + Duration::from_secs(30);
        while !done.exists() {
            assert!(Instant::now() < by, "the harness never did {script}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The fake reports `report` from its own process (its hook, as Claude Code runs one).
    fn says(&self, report: Value) {
        self.says_in_order(&[report]);
    }

    // Keep one hook process per report. The test driver's round trip and
    // the stand-in's wait for a new script do not belong between hooks.
    fn says_in_order(&self, reports: &[Value]) {
        let script: String = reports.iter().map(|report| format!("say '{report}'\n")).collect();
        self.harness_does(&script);
    }

    /// A `claude` the agent runs inside its run (a nested one) reports `report`: under that
    /// name, a program of its own between its hook and the agent's harness that isn't a shell
    /// (coreutils' `timeout`, which every host has: it forks the hook and waits for it). The
    /// hook's return is the proof it was sent: where the program can't be run, nothing is
    /// reported, and "nothing moved" would pass for "nothing sent".
    fn nested_says(&self, report: Value) {
        self.nested_after(None, report);
    }

    fn nested_after(&self, first: Option<Value>, report: Value) {
        let sent = self.dir.join("fake/nested.sent");
        let _ = std::fs::remove_file(&sent);
        let before = first.map(|r| format!("say '{r}'\n")).unwrap_or_default();
        self.harness_does(&format!("{before}printf '%s' '{report}' > \"$D/nested.json\"\n(exec -a claude timeout 30 sh -c \"$HOOK\") < \"$D/nested.json\" > /dev/null && : > \"$D/nested.sent\"\n"));
        assert!(sent.exists(), "the nested claude's report was never sent (`timeout 30 sh -c HOOK` failed)");
    }

    /// What tree `t`'s Activity asks of its people of an agent's conversation, as a person
    /// lists it: each item's line and how it stands, every one leading to agent `a`'s
    /// Conversation section.
    fn asked_to_choose(&self) -> Vec<(String, ActivityState)> {
        let asked =
            Request::ActivityList { tree_id: "t".into(), kinds: vec![ActivityKind::WantsYou], archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false };
        let Some(ResponseData::Activity(page)) = self.ok(asked).data else { panic!("no Activity") };
        page.items
            .into_iter()
            .map(|i| {
                assert_eq!(i.target, ActivityTarget::Conversation { handle: "a".into() });
                (i.line, i.state)
            })
            .collect()
    }

    /// Each start's (what it asked for, the id) as the fake was given them.
    fn starts(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("fake/argv.log")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    /// Starts `a`, and waits till its harness's start has been heard and its record saved.
    fn start_agent(&self) -> AgentView {
        let before = self.starts().len();
        self.ok(Request::AgentStart { tree_id: "t".into(), handle: "a".into() });
        let by = Instant::now() + Duration::from_secs(30);
        while self.starts().len() == before {
            assert!(Instant::now() < by, "its harness never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        // (Its harness's start reported: a step done after it is after it.)
        self.harness_does(":\n");
        self.agent()
    }

    fn stop_agent(&self) {
        self.ok(Request::AgentStop { tree_id: "t".into(), handle: "a".into(), tree_subtree: false });
        self.until("stopped", |a| !a.state.is_live());
    }

    fn use_conversation(&self, id: Option<&str>) -> AgentView {
        let Some(ResponseData::Agent(a)) = self.ok(Request::SessionUse { tree_id: "t".into(), handle: "a".into(), conversation_id: id.map(str::to_owned), conversation_cli: None }).data else { panic!("no agent") };
        a
    }
}

fn session_start(id: &str, source: &str) -> Value {
    json!({ "hook_event_name": "SessionStart", "session_id": id, "source": source })
}

fn turn_end(id: &str) -> Value {
    json!({ "hook_event_name": "Stop", "session_id": id })
}

fn session_end(id: &str) -> Value {
    json!({ "hook_event_name": "SessionEnd", "session_id": id, "reason": "resume" })
}

fn left(a: &AgentView) -> Vec<(String, ConversationChange)> {
    a.lineage.left.iter().map(|l| (l.id.clone(), l.via)).collect()
}

/// Its own `/clear` is followed, and its restart resumes the conversation it went on in
/// (2026-12-08: the lead came back in the one it had cleared, "verified"); a `claude` it
/// runs itself changes nothing, and is said nowhere.
#[test]
fn a_clear_is_followed_and_its_restart_resumes_where_it_is() {
    let d = Daemon::start();
    let a = d.start_agent();
    let first = a.lineage.conversation_id.clone().expect("a fresh conversation's id");
    assert_eq!(d.starts(), [format!("startup {first}")]);
    d.record(&first, None, "plum");

    // (Its `/clear`: a new id, whose record its first turn writes.)
    d.says(session_start("c1ea0000-0000-4000-8000-000000000001", "clear"));
    let a = d.until("following its /clear", |a| a.lineage.conversation_id.as_deref() == Some("c1ea0000-0000-4000-8000-000000000001"));
    assert_eq!(left(&a), [(first.clone(), ConversationChange::Clear)]);
    assert!(a.lineage.unsure.is_none());
    let changed = d.events("conversation_changed");
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!((changed[0].1["from"].as_str(), changed[0].1["to"].as_str()), (Some(first.as_str()), Some("c1ea0000-0000-4000-8000-000000000001")));

    // (A nested `claude`, its own conversation begun from the agent's: never the agent's.)
    d.record("0e57ed00-0000-4000-8000-000000000002", Some(("c1ea0000-0000-4000-8000-000000000001", "subprocess")), "nested");
    d.nested_says(session_start("0e57ed00-0000-4000-8000-000000000002", "startup"));
    d.nested_says(turn_end("0e57ed00-0000-4000-8000-000000000002"));
    d.record("c1ea0000-0000-4000-8000-000000000001", Some((&first, "clear")), "pear");
    d.says(turn_end("c1ea0000-0000-4000-8000-000000000001"));
    let a = d.agent();
    assert_eq!(a.lineage.conversation_id.as_deref(), Some("c1ea0000-0000-4000-8000-000000000001"));
    assert!(a.lineage.unsure.is_none() && d.events("conversation_to_choose").is_empty(), "a nested claude was taken for the agent's: {:?}", a.lineage.unsure);

    // (Restarted: it resumes the one it is in, its harness's word proving it.)
    d.stop_agent();
    d.start_agent();
    assert_eq!(d.starts().last().map(String::as_str), Some("resume c1ea0000-0000-4000-8000-000000000001"));
    d.until("its resume proven", |a| a.lineage.resume_verified && a.lineage.conversation_id.as_deref() == Some("c1ea0000-0000-4000-8000-000000000001"));
}

/// What can't be proven its own (a fork: Claude Code's `/branch`, whose report is a fork's,
/// which may leave the agent where it was) leaves the record where it was, marked, and asks it of
/// the tree's people in Activity; `oa session list` shows the one its harness named; its
/// start is refused, naming both and the verb a person chooses with, and goes on once they
/// have, Activity's item then answered; a tree's start passes over it, said once.
#[test]
fn an_unproven_change_is_a_persons_to_choose_in_one_step() {
    let d = Daemon::start();
    d.record("c0ffee00-0000-4000-8000-000000000001", None, "plum");
    d.use_conversation(Some("c0ffee00-0000-4000-8000-000000000001"));
    d.start_agent();
    assert_eq!(d.starts(), ["resume c0ffee00-0000-4000-8000-000000000001"]);
    d.until("its resume proven", |a| a.lineage.resume_verified);

    d.record("f0f00000-0000-4000-8000-000000000002", None, "fig");
    d.says(session_start("f0f00000-0000-4000-8000-000000000002", "fork"));
    let a = d.until("unsure", |a| a.lineage.unsure.is_some());
    assert_eq!(a.lineage.conversation_id.as_deref(), Some("c0ffee00-0000-4000-8000-000000000001"));
    assert_eq!(a.lineage.unsure.as_ref().and_then(|u| u.reported.as_deref()), Some("f0f00000-0000-4000-8000-000000000002"));
    assert_eq!(d.events("conversation_to_choose").len(), 1);
    assert_eq!(d.asked_to_choose(), [("a’s conversation may have changed: choose the one it resumes".to_owned(), ActivityState::Open)]);
    let Some(ResponseData::Conversations(listed)) = d.ok(Request::SessionList { tree_id: "t".into(), handle: "a".into() }).data else { panic!("no list") };
    let listed: Vec<(&str, bool, bool, Option<&str>)> = listed.iter().map(|c| (c.id.as_str(), c.current, c.reported, c.first_words.as_deref())).collect();
    assert_eq!(listed, [("c0ffee00-0000-4000-8000-000000000001", true, false, Some("plum")), ("f0f00000-0000-4000-8000-000000000002", false, true, Some("fig"))]);
    // (Never chosen under a running harness, which goes on writing the one it is in.)
    let running = d.ask(Request::SessionUse { tree_id: "t".into(), handle: "a".into(), conversation_id: Some("f0f00000-0000-4000-8000-000000000002".into()), conversation_cli: None }).unwrap();
    assert_eq!(running.error_code.as_deref(), Some("running"), "{:?}", running.error);

    d.stop_agent();
    let refused = d.ask(Request::AgentStart { tree_id: "t".into(), handle: "a".into() }).unwrap();
    assert_eq!(refused.error_code.as_deref(), Some("conversation_to_choose"), "{:?}", refused.error);
    let why = refused.error.unwrap_or_default();
    for named in ["oa session use t a c0ffee00-0000-4000-8000-000000000001", "oa session use t a f0f00000-0000-4000-8000-000000000002", "oa session use t a --fresh"] {
        assert!(why.contains(named), "{named} not in: {why}");
    }
    for _ in 0..2 {
        assert!(d.ask(Request::TreeUp { tree_id: "t".into(), tag: None, stagger_ms: Some(0) }).unwrap().ok);
    }
    assert_eq!(d.events("passed_over").len(), 1, "said again at each tree start");
    assert!(!d.agent().state.is_live());
    // (Another agent of its folder can't be put in its conversation: two harnesses in one
    // write over each other.)
    let mut b = AgentManifest::minimal("t", "b", CliKind::Claude, d.work.to_string_lossy());
    b.parent_handle = Some("lead".into());
    b.policy.allow_token_pool = false;
    d.ok(Request::AgentUpsert { manifest: b, start_now: false });
    let theirs = d.ask(Request::SessionUse { tree_id: "t".into(), handle: "b".into(), conversation_id: Some("c0ffee00-0000-4000-8000-000000000001".into()), conversation_cli: None }).unwrap();
    assert_eq!(theirs.error_code.as_deref(), Some("not_its_conversation"), "{:?}", theirs.error);

    // (A person chooses: the one its harness named.)
    let a = d.use_conversation(Some("f0f00000-0000-4000-8000-000000000002"));
    assert!(a.lineage.unsure.is_none());
    assert_eq!(d.asked_to_choose(), [("a’s conversation may have changed: choose the one it resumes".to_owned(), ActivityState::Answered)]);
    assert_eq!(left(&a), [("c0ffee00-0000-4000-8000-000000000001".to_owned(), ConversationChange::Person)]);
    d.start_agent();
    assert_eq!(d.starts().last().map(String::as_str), Some("resume f0f00000-0000-4000-8000-000000000002"));
}

/// A resume its harness goes on with under a new id is the conversation asked for where
/// that id's record says it was begun from it (followed and proven), and a mismatch where
/// not (followed, the one asked for kept). `/clear`s the daemon never heard are followed on
/// their records' own word, through `/clear` alone: while it runs, at a turn's end; a
/// stopped agent's start asks.
#[test]
fn a_new_id_is_followed_on_its_records_word_alone() {
    let d = Daemon::start();
    d.record("a5ced000-0000-4000-8000-000000000001", None, "plum");
    d.use_conversation(Some("a5ced000-0000-4000-8000-000000000001"));
    d.record("9e0e0000-0000-4000-8000-000000000002", Some(("a5ced000-0000-4000-8000-000000000001", "resume")), "plum again");
    std::fs::write(d.dir.join("fake/start-as"), "9e0e0000-0000-4000-8000-000000000002").unwrap();
    d.start_agent();
    let a = d.until("following its resume", |a| a.lineage.conversation_id.as_deref() == Some("9e0e0000-0000-4000-8000-000000000002"));
    assert!(a.lineage.resume_verified && !matches!(a.state, olo_armada_proto::AgentState::ResumeMismatch { .. }), "{:?}", a.state);

    // (Not begun from it: a mismatch, said.)
    d.stop_agent();
    d.record("bad00000-0000-4000-8000-000000000003", None, "elsewhere");
    std::fs::write(d.dir.join("fake/start-as"), "bad00000-0000-4000-8000-000000000003").unwrap();
    d.start_agent();
    let a = d.until("following the one it went on in", |a| a.lineage.conversation_id.as_deref() == Some("bad00000-0000-4000-8000-000000000003"));
    assert!(!a.lineage.resume_verified);
    let mismatch = d.events_where(|e| e.kind == olo_armada_proto::EventKind::ResumeMismatch);
    assert_eq!(mismatch.len(), 1, "{mismatch:?}");
    assert_eq!((mismatch[0].1["expected"].as_str(), mismatch[0].1["actual"].as_str()), (Some("9e0e0000-0000-4000-8000-000000000002"), Some("bad00000-0000-4000-8000-000000000003")));
    assert_eq!(left(&a).last().map(|l| l.0.as_str()), Some("9e0e0000-0000-4000-8000-000000000002"));

    // (Two `/clear`s unheard, met at a turn's end: followed through both.)
    d.record("c1000000-0000-4000-8000-000000000004", Some(("bad00000-0000-4000-8000-000000000003", "clear")), "one");
    d.record("c2000000-0000-4000-8000-000000000005", Some(("c1000000-0000-4000-8000-000000000004", "clear")), "two");
    d.says(turn_end("c2000000-0000-4000-8000-000000000005"));
    let a = d.until("following the chain", |a| a.lineage.conversation_id.as_deref() == Some("c2000000-0000-4000-8000-000000000005"));
    let ids: Vec<String> = left(&a).into_iter().rev().take(2).map(|l| l.0).collect();
    assert_eq!(ids, ["c1000000-0000-4000-8000-000000000004", "bad00000-0000-4000-8000-000000000003"]);
    // (Begun otherwise than by `/clear`: never followed on a turn's word.)
    d.record("b2000000-0000-4000-8000-000000000006", Some(("c2000000-0000-4000-8000-000000000005", "branch")), "three");
    d.says(turn_end("b2000000-0000-4000-8000-000000000006"));
    let a = d.until("unsure", |a| a.lineage.unsure.is_some());
    assert_eq!(a.lineage.conversation_id.as_deref(), Some("c2000000-0000-4000-8000-000000000005"));

    // (Stopped with a `/clear` behind it never heard (a build before this one): its start
    // asks, naming the one begun from it.)
    d.stop_agent();
    d.use_conversation(Some("c2000000-0000-4000-8000-000000000005"));
    d.record("c3000000-0000-4000-8000-000000000007", Some(("c2000000-0000-4000-8000-000000000005", "clear")), "four");
    let refused = d.ask(Request::AgentStart { tree_id: "t".into(), handle: "a".into() }).unwrap();
    assert_eq!(refused.error_code.as_deref(), Some("conversation_to_choose"), "{:?}", refused.error);
    assert!(refused.error.unwrap_or_default().contains("c3000000-0000-4000-8000-000000000007"));
}

/// A stop of a Claude Code agent warns of nothing in the daemon's log, where a stranger's
/// reach for the agent's socket still does. Its harness's `SessionEnd` hook, run as it ends,
/// reaches its run's own socket after the stop took the run out: refused there at once, as
/// a process of its own run being ended, and logged below the log's level (it warned at
/// every stop, the lead's run of 1208-221005).
#[test]
fn a_stop_warns_of_nothing_and_a_strangers_reach_still_warns() {
    let d = Daemon::start();
    d.start_agent();
    let log = d.dir.join("daemon.log");
    let warned = || std::fs::read_to_string(&log).unwrap().lines().filter(|l| l.contains("WARN")).map(str::to_owned).collect::<Vec<_>>();
    // (A stranger: this test's own process, no agent's, at the agent's own socket.)
    let sock = PathBuf::from(std::fs::read_to_string(d.dir.join("fake/sock")).unwrap());
    let reply = olo_armadad::server::unix_rpc(&sock, &RpcEnvelope { id: 1, caller: CallerContext::default(), request: Request::DaemonStatus }).expect("its socket answers");
    assert_eq!((reply.ok, reply.error_code.as_deref()), (false, Some("not_yours")));
    let before = warned();
    assert!(before.iter().any(|l| l.contains("refused") && l.contains("no agent’s")), "a stranger's reach wasn't warned of: {before:?}");

    d.stop_agent();
    let (end, by) = (d.dir.join("fake/end.out"), Instant::now() + Duration::from_secs(30));
    while !end.exists() {
        assert!(Instant::now() < by, "its harness's SessionEnd at its stop was never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(std::fs::read_to_string(&end).unwrap(), "", "its SessionEnd at its stop was answered");
    assert_eq!(warned(), before, "its stop warned");
}

/// Claude Code's `/branch` is followed where its harness says both halves (2.1.339, run
/// 1208-190541: `SessionEnd` of the one it was in, then `SessionStart` `source: fork` under the
/// branch's id, and the branch's record a copy of the one before), heard in either order, and
/// its restart resumes the branch. A fork otherwise is asked of a person, never followed: its
/// start alone (an agent started before the daemon gave the `SessionEnd` hook; Claude Code's
/// `/fork`), after a nested `claude`'s `SessionEnd`, with a report of its harness's between, a
/// branch of another, or begun in another program just after its harness's `SessionEnd`
/// (Claude Code's `/background`). Its harness's `SessionEnd` at a stop, its run ended, changes
/// nothing and says nothing.
#[test]
fn a_branch_is_followed_where_its_harness_says_both_halves() {
    let d = Daemon::start();
    let x = "b0000000-0000-4000-8000-000000000001";
    d.record(x, None, "plum");
    d.use_conversation(Some(x));
    d.start_agent();
    d.until("its resume proven", |a| a.lineage.resume_verified);

    // (As 2.1.339 says it: the one it was in ended, then the branch begun.)
    let y = "b1000000-0000-4000-8000-000000000002";
    d.branched(y, x, "plum, branched");
    d.says_in_order(&[session_end(x), session_start(y, "fork")]);
    let a = d.until("following its /branch", |a| a.lineage.conversation_id.as_deref() == Some(y));
    assert_eq!(left(&a).last(), Some(&(x.to_owned(), ConversationChange::Fork)));
    // (Each half a hook process of its own: heard the other way round, the same.)
    let z = "b2000000-0000-4000-8000-000000000003";
    d.branched(z, y, "plum, branched twice");
    d.says_in_order(&[session_start(z, "fork"), session_end(y)]);
    let a = d.until("following its second /branch", |a| a.lineage.conversation_id.as_deref() == Some(z));
    assert!(a.lineage.unsure.is_none() && d.events("conversation_to_choose").is_empty(), "a /branch asked: {:?}", a.lineage.unsure);
    let changed = d.events("conversation_changed");
    let changed: Vec<(Option<&str>, Option<&str>, Option<&str>)> = changed.iter().map(|(_, p)| (p["from"].as_str(), p["to"].as_str(), p["via"].as_str())).collect();
    assert_eq!(changed, [(None, Some(x), Some("person")), (Some(x), Some(y), Some("fork")), (Some(y), Some(z), Some("fork"))]);

    // (Stopped: its harness's `SessionEnd` then, of the branch it is in and its run ended,
    // changes nothing and says nothing.)
    d.harness_does(&format!("id={z}\n"));
    let lineage = d.agent().lineage;
    let said_before = (d.events("conversation_changed").len(), d.events("conversation_to_choose").len());
    d.stop_agent();
    let (end, by) = (d.dir.join("fake/end.out"), Instant::now() + Duration::from_secs(30));
    while !end.exists() {
        assert!(Instant::now() < by, "its harness's SessionEnd at its stop was never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(std::fs::read_to_string(&end).unwrap(), "", "its SessionEnd at its stop was answered");
    let after = d.agent().lineage;
    assert_eq!((after.conversation_id, after.left.len(), after.unsure.is_none()), (lineage.conversation_id, lineage.left.len(), true));
    assert_eq!((d.events("conversation_changed").len(), d.events("conversation_to_choose").len()), said_before);
    d.start_agent();
    assert_eq!(d.starts().last().map(String::as_str), Some(&*format!("resume {z}")));
    d.until("its resume proven", |a| a.lineage.resume_verified && a.lineage.conversation_id.as_deref() == Some(z));

    // (What can't be proven: each asked, never followed.)
    let asked = |id: &str, what: &str| {
        let a = d.until(what, |a| a.lineage.unsure.as_ref().and_then(|u| u.reported.as_deref()) == Some(id));
        assert_eq!(a.lineage.conversation_id.as_deref(), Some(z), "{what}: followed");
    };
    let w = "f1000000-0000-4000-8000-000000000004";
    d.branched(w, z, "a fork's start alone");
    d.says(session_start(w, "fork"));
    asked(w, "a fork's start alone, asked once its other half wasn't heard");
    let v = "f2000000-0000-4000-8000-000000000005";
    d.branched(v, z, "after a nested claude's end");
    d.nested_says(session_end(z));
    d.says(session_start(v, "fork"));
    asked(v, "a fork after a nested claude's SessionEnd");
    let u = "f3000000-0000-4000-8000-000000000006";
    d.branched(u, z, "a turn between");
    d.says_in_order(&[session_end(z), turn_end(z), session_start(u, "fork")]);
    asked(u, "a fork with a turn's report between");
    let t = "f4000000-0000-4000-8000-000000000007";
    d.branched(t, w, "a branch of another");
    d.says_in_order(&[session_end(z), session_start(t, "fork")]);
    asked(t, "a branch of another conversation");
    let s = "f5000000-0000-4000-8000-000000000008";
    d.branched(s, z, "gone on in the background");
    d.nested_after(Some(session_end(z)), session_start(s, "fork"));
    asked(s, "a fork begun in another program just after its harness's SessionEnd");
    assert_eq!(d.events("conversation_to_choose").len(), 5);
    assert_eq!(d.events("conversation_changed").len(), 3);
}
