use super::*;
use olo_armada_proto::KeptBecause;
use std::io::Write as _;

const HANG_GUARD_SECS: u64 = 75;
const SNAPSHOT: &str = include_str!("../../../../agent-screen/tests/fixtures/codex-0.177.1-faster-model.snap");
// Codex rust-v0.177.1, tui/src/chatwidget/snapshots, rate_limit_switch_prompt_popup
// and safety_buffering_retry_prompt. The Astra menus below came from the live TUI.
const WRAPPED_LIMIT: &str = include_str!("../../../../agent-screen/tests/fixtures/codex-0.177.1-rate-limit-switch.snap");
const LIMIT: &str = include_str!("../../../../agent-screen/tests/fixtures/codex-0.174.0-rate-limit-switch.txt");
const LIMIT_NO_FOOTER: &str =
    "  Approaching rate limits\n  Switch to gpt-6-luna for lower credit usage?\n› 1. Switch to gpt-6-luna\n  2. Keep current model\n  3. Keep current model (never show again)\n";
const PROMPT: &str = include_str!("../../../../agent-screen/tests/fixtures/codex-0.174.0-at-prompt.txt");
const CLAUDE_PROMPT: &str = include_str!("../../../../agent-screen/tests/fixtures/claude-2.1.339-at-work-under-a-draft.txt");
const REMAP_ACCEPT: &str = "[tui.keymap.list]\naccept = [\"2\"]\n";
const FAKE_CODEX: &str = r#"#!/usr/bin/python3
import os, select, socket, sys, tty
from pathlib import Path

if "--version" in sys.argv:
    print("codex-cli 0.177.1")
    sys.exit(0)
assert Path(os.environ["HOME"]).resolve() == Path.cwd().parent / "home"
assert Path(os.environ["CODEX_HOME"]).resolve() == Path.cwd().parent / "codex"
Path("start-effort").write_text(next((arg for arg in sys.argv if arg.startswith("model_reasoning_effort=")), "default"))
tty.setraw(0)
mode = "prompt"
draft = bytearray()
keys = Path("keys").open("ab", buffering=0)

def draw(screen, cursor=""):
    os.write(1, ("\x1b[2J\x1b[H" + "\r\n".join(screen.splitlines()) + cursor).encode())

def composer():
    return "\n".join(Path("prompt").read_text().splitlines()[-5:])

def prompt():
    if draft:
        draw("─" * 50 + "\n› " + draft.decode("ascii") + "\n" + "─" * 50 +
             "\n  GPT-5.5 default · /made-up/work", "\x1b[2;%dH" % (3 + len(draft)))
    else:
        draw(Path("prompt").read_text())
    Path("composer").write_bytes(draft)

prompt()
while True:
    if Path("next").exists():
        command = Path("next").read_text()
        Path("next").unlink()
        if command == "barrier":
            while select.select([0], [], [], 0)[0]:
                keys.write(os.read(0, 4096))
            Path("barrier").touch()
            continue
        mode = command
        if mode == "quit":
            sys.exit(0)
        if mode == "effort":
            effort = "xhigh"
            draw(Path("astra").read_text())
        elif mode == "prompt":
            prompt()
        elif mode == "working":
            draw("• Working (1s • esc to interrupt)\n" + composer())
        elif mode == "quote":
            draw(Path("menu").read_text() + "\n" + composer())
        elif mode == "drawing":
            draw(Path("menu").read_text().split("No action is required.")[0])
        elif mode == "rate-drawing":
            menu = Path("menu").read_text()
            draw(menu[:menu.index("  3.")])
        else:
            draw(Path("menu").read_text())
    if not select.select([0], [], [], .01)[0]:
        continue
    if mode in ("race", "race-held"):
        # A reply closes the picker before Codex reads its shortcut.
        # Let the watcher see the empty composer while the key is queued.
        if mode == "race-held":
            # A program can deny the watcher a fresh descriptor for its PTY.
            import fcntl, termios
            fcntl.ioctl(0, termios.TIOCEXCL)
        with socket.socket(socket.AF_UNIX) as gate:
            gate.bind("read-key")
            gate.listen()
            prompt()
            gate.accept()[0].close()
        mode = "prompt" if mode == "race" else "hold-draft"
    key = os.read(0, 1 if mode == "prompt" and not draft else 4096)
    if not key:
        sys.exit(0)
    if mode == "hold-draft" and key == b"2":
        fcntl.ioctl(0, termios.TIOCNXCL)
    keys.write(key)
    if mode == "offer" and key == b"\x1b":
        mode = "prompt"
        prompt()
        continue
    if mode == "effort":
        if key == b"\x1b" and effort == "models":
            mode = "prompt"
            draw(Path("back").read_text())
            continue
        if key == b"\x1b[1;2A":
            draw(Path("astra").read_text())
            effort = "persistent"
        elif key == b"\x1b[1;2B":
            effort = "max"
        else:
            next_screen = {
                ("persistent", b"/model"): "slash-model",
                ("xhigh", b"/model"): "slash-model",
                ("efforts", b"\x1b"): "models",
                ("slash-model", b"\r"): "models",
                ("models", b"\r"): "efforts",
                ("efforts", b"6"): "more",
                ("more", b"\x1b[B"): "select-ultra",
                ("select-ultra", b"s"): "ultra",
            }
            effort = next_screen.get((effort, key), "unexpected")
        if effort in ("persistent", "max"):
            draw(Path("astra").read_text().replace("xhigh", effort))
        else:
            draw(Path(effort).read_text())
        continue
    if mode == "hold-draft":
        if key == b"2":
            draft.extend(key)
        continue
    if mode != "prompt":
        continue
    if key == b"\x7f":
        del draft[-1:]
        prompt()
    elif key == b"2" and not draft:
        draft.extend(key)
        prompt()
    elif b"\r" in key:
        draft.clear()
        prompt()
"#;

struct CodexWaitPty {
    eng: Arc<ArmadaEngine>,
    dir: TestDir,
}

impl CodexWaitPty {
    fn new(cli: CliKind, auto_approve: bool, menu: &str, custom_keys: bool) -> Self {
        let id = new_id();
        let dir = TestDir(std::env::temp_dir().join(format!("ow{}", &id[id.len() - 6..])));
        let work = dir.join("work");
        let home = dir.join("home");
        let run = dir.join("run");
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&run).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let prompt = if cli == CliKind::Claude { CLAUDE_PROMPT.lines().skip(4).collect::<Vec<_>>().join("\n").replace("half typed words, theirs", "") } else { PROMPT.trim().into() };
        std::fs::write(work.join("prompt"), prompt).unwrap();
        std::fs::write(work.join("menu"), menu).unwrap();
        let eng = ArmadaEngine::open_in(dir.join("state"), dir.join("daemon"), home, "dana".into(), run).unwrap();
        eng.db.upsert_tree(&serde_json::from_value(serde_json::json!({"tree_id": "site", "name": "Site", "root_cwd": work, "owner_role_handle": "lead"})).unwrap()).unwrap();
        let fake = write_fake_script(&work, "fake", FAKE_CODEX);
        eng.agy_auth.override_cli(cli, fake);
        let mut lead = AgentManifest::minimal("site", "lead", CliKind::Codex, work.to_string_lossy());
        lead.role = Some("lead".into());
        eng.db.upsert_agent(&lead).unwrap();
        let mut manifest = AgentManifest::minimal("site", "builder", cli, work.to_string_lossy());
        manifest.parent_handle = Some("lead".into());
        if cli == CliKind::Codex {
            manifest.model = Some("gpt-6.3-astra".into());
            manifest.effort = Some(Effort::XHigh);
        }
        manifest.policy.allow_token_pool = false;
        manifest.policy.auto_approve = auto_approve;
        manifest.policy.auto_approve_after_secs = 1;
        let codex_home = dir.join("codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        if custom_keys {
            std::fs::write(codex_home.join("config.toml"), REMAP_ACCEPT).unwrap();
        }
        manifest.env.insert("CODEX_HOME".into(), codex_home.to_string_lossy().into_owned());
        let rig = Self { eng, dir };
        let reply = ask(&rig.eng, &CallerContext::operator(), Request::AgentUpsert { manifest, start_now: true });
        assert!(reply.ok, "{:?}", reply.error);
        rig
    }

    fn draw(&self, mode: &str) {
        // Publish a whole command to the foreground program.
        let work = self.dir.join("work");
        let mut file = std::fs::File::create(work.join("command")).unwrap();
        file.write_all(mode.as_bytes()).unwrap();
        std::fs::rename(work.join("command"), work.join("next")).unwrap();
    }

    fn state(&self) -> AgentState {
        self.eng.db.get_agent("site", "builder").unwrap().state
    }

    fn agent_view(&self) -> olo_armada_proto::AgentView {
        let reply = ask(&self.eng, &CallerContext::operator(), Request::AgentList { tree_id: Some("site".into()), tag: None, include_screens: false });
        let Some(ResponseData::Agents(agents)) = reply.data else { panic!("expected the agent: {:?}", reply.error) };
        agents.into_iter().find(|agent| agent.handle == "builder").unwrap()
    }

    fn count(&self) -> u64 {
        self.agent_view().codex_wait_menu_dismissals
    }

    fn rate_limit_count(&self) -> u64 {
        // Read the same field as `oa agent show --json`, including older daemons.
        serde_json::to_value(self.agent_view()).unwrap()["codex_rate_limit_keeps"].as_u64().unwrap_or(0)
    }

    fn keys(&self) -> Vec<u8> {
        std::fs::read(self.dir.join("work/keys")).unwrap_or_default()
    }

    fn all_queued_bytes(&self) -> Vec<u8> {
        let barrier = self.dir.join("work/barrier");
        if barrier.exists() {
            std::fs::remove_file(&barrier).unwrap();
        }
        self.draw("barrier");
        until("the foreground program acknowledged all queued bytes", HANG_GUARD_SECS, &|| barrier.exists());
        self.keys()
    }

    fn visible(&self, expected: impl Fn(&str) -> bool) -> bool {
        self.eng.ptys.get("site", "builder").is_some_and(|pty| expected(&pty.active_bottom_text(u16::MAX)))
    }

    fn wait_for_redraw_check(&self) {
        for _ in 0..2 {
            let at = self.eng.monitor_heartbeat_ms.load(Ordering::Relaxed);
            until("the watcher checked the redrawn menu", HANG_GUARD_SECS, &|| self.eng.monitor_heartbeat_ms.load(Ordering::Relaxed) != at);
        }
    }

    fn send(&self, text: &str) -> SendReceipt {
        let reply = ask(
            &self.eng,
            &person("dana"),
            Request::Send {
                selector: TargetSelector { tree_id: "site".into(), handles: vec!["builder".into()], ..Default::default() },
                envelope: from_lead(),
                text: text.into(),
                pin: false,
                place: None,
                about: None,
                files: Vec::new(),
            },
        );
        let Some(ResponseData::Receipts(mut receipts)) = reply.data else { panic!("expected a receipt: {:?}", reply.error) };
        receipts.remove(0)
    }

    fn close_picker_before_reading_key(&self, mode: &str) {
        let gate = self.dir.join("work/read-key");
        self.draw(mode);
        until("the picker closed before the shortcut was read", HANG_GUARD_SECS, &|| gate.exists() && self.visible(|screen| screen.contains("Ask Codex to do anything")));
        self.wait_for_redraw_check();
        assert_eq!(self.count(), 0, "the watcher counted a shortcut Codex hasn't read");
        std::os::unix::net::UnixStream::connect(gate).unwrap();
    }

    fn rate_limit_notices(&self, outcome: &str) -> usize {
        events_of(&self.eng, EventKind::DaemonNotice).iter().filter(|event| event.payload["codex_rate_limit_menu"] == outcome).count()
    }

    fn check_persons_rate_limit_question(&self, outcome: &str, expected_keys: &[u8]) {
        until("Armada left the menu to a person", HANG_GUARD_SECS, &|| self.rate_limit_notices(outcome) > 0);
        self.wait_for_redraw_check();
        let agent = self.agent_view();
        let AgentState::WaitingQuestion(question) = agent.state else { panic!("{outcome} should be a terminal question, got {:?}", agent.state) };
        assert_eq!(question.dialog.as_deref(), Some(olo_armada_proto::CODEX_RATE_LIMIT_SWITCH_DIALOG));
        assert!(question.options.is_empty());
        let lead = agent_caller(&self.eng, "site", "lead");
        let asked = ask(
            &self.eng,
            &lead,
            Request::Wait { tree_id: "site".into(), handles: vec!["builder".into()], waits_for: vec![olo_armada_proto::WaitFor::Asking], timeout_secs: 0, peek: true },
        );
        let Some(ResponseData::Waited(waited)) = asked.data else { panic!("expected a wait result: {:?}", asked.error) };
        assert_eq!(waited.happenings.len(), 1);
        assert_eq!(waited.happenings[0].question.as_ref(), Some(&question));

        for request in [
            Request::SendKey { tree_id: "site".into(), handle: "builder".into(), key: "enter".into() },
            Request::AnswerQuestion { tree_id: "site".into(), handle: "builder".into(), question_id: question.question_id.clone(), answer: "1".into() },
        ] {
            let reply = ask(&self.eng, &lead, request);
            assert_eq!(reply.error_code.as_deref(), Some("persons_dialog"), "{:?}", reply.error);
        }

        self.draw("rate-drawing");
        self.eng.turn_clock(2_000);
        self.wait_for_redraw_check();
        self.draw("menu");
        self.wait_for_redraw_check();
        let agent = self.agent_view();
        assert!(agent.auto_approve && agent.auto_answer.is_none());
        assert_eq!(agent.state, AgentState::WaitingQuestion(question));
        assert_eq!(events_of(&self.eng, EventKind::QuestionNeeded).len(), 1);
        assert_eq!(self.rate_limit_notices(outcome), 1);
        assert_eq!(self.all_queued_bytes(), expected_keys);
    }
}

impl Drop for CodexWaitPty {
    fn drop(&mut self) {
        let _ = ask(&self.eng, &CallerContext::operator(), Request::AgentStop { tree_id: "site".into(), handle: "builder".into(), tree_subtree: false });
    }
}

fn faster_model_snapshot() -> &'static str {
    SNAPSHOT.split_once("\n---\n").unwrap().1
}

fn astra_at_prompt() -> CodexWaitPty {
    let rig = CodexWaitPty::new(CliKind::Codex, false, LIMIT, false);
    until("the original composer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
    for name in ["astra", "back", "slash-model", "models", "efforts", "more", "select-ultra", "ultra"] {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../agent-screen/tests/fixtures/codex-0.177.1-{name}.txt"));
        std::fs::copy(source, rig.dir.join("work").join(name)).unwrap();
    }
    rig.draw("effort");
    until("the Astra footer", HANG_GUARD_SECS, &|| rig.visible(|s| s.contains("GPT-6.3-Astra xhigh")));
    rig
}

#[test]
fn an_incomplete_ultra_picker_returns_to_the_prompt_before_the_next_message() {
    let rig = astra_at_prompt();
    // The first two screens match, but this account has no More reasoning entry.
    let path = rig.dir.join("work/efforts");
    let menu = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, menu.lines().filter(|l| !l.contains("More reasoning")).collect::<Vec<_>>().join("\n")).unwrap();
    let r = ask(&rig.eng, &CallerContext::operator(), Request::VerbSetEffort { tree_id: "site".into(), handle: "builder".into(), effort: Effort::Ultra });
    assert!(matches!(r.data, Some(ResponseData::Verb(ref result)) if !result.applied));
    assert_eq!(rig.agent_view().effort, Some(Effort::Ultra));
    assert_eq!(rig.keys(), b"/model\r\r\x1b\x1b");
    assert!(rig.visible(|s| super::super::codex_wait::may_paste(s, s)));
    rig.send("Check the totals.");
    until("the next message reached the empty composer", HANG_GUARD_SECS, &|| rig.keys().ends_with(b"\r") && kept_ids(&rig.eng, "builder").is_empty());
    assert!(String::from_utf8_lossy(&rig.keys()).contains("Check the totals."));
}

#[test]
fn codex_changes_effort_only_at_an_empty_prompt_and_keeps_it_for_restart() {
    let rig = astra_at_prompt();
    let set = |effort| {
        let r = ask(&rig.eng, &CallerContext::operator(), Request::VerbSetEffort { tree_id: "site".into(), handle: "builder".into(), effort });
        let Some(ResponseData::Verb(result)) = r.data else { panic!("{:?}", r.error) };
        assert!(result.supported);
        assert_eq!(rig.agent_view().effort, Some(effort));
        result
    };
    for level in [Effort::Persistent, Effort::Ultra, Effort::Max] {
        let result = set(level);
        assert!(result.applied, "{result:?} {:?}", rig.keys());
        assert_eq!(result.effective_effort, Some(level));
        assert_eq!(rig.agent_view().shown_effort(), Some(level));
        assert!(!rig.agent_view().restart_pending);
    }
    let sent = rig.keys();
    assert_eq!(sent, b"\x1b[1;2A/model\r\r6\x1b[Bs\x1b[1;2B");
    rig.draw("working");
    until("the agent is busy", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Working));
    let result = set(Effort::High);
    assert!(!result.applied && rig.agent_view().restart_pending);
    assert_eq!(rig.all_queued_bytes(), sent);
}

#[test]
fn codex_takes_the_effort_saved_while_busy_or_stopped_on_its_next_start() {
    let rig = CodexWaitPty::new(CliKind::Codex, false, LIMIT, false);
    let lead = agent_caller(&rig.eng, "site", "lead");
    let args = rig.dir.join("work/start-effort");
    let stop = || {
        let reply = ask(&rig.eng, &lead, Request::AgentStop { tree_id: "site".into(), handle: "builder".into(), tree_subtree: false });
        assert!(reply.ok, "{:?}", reply.error);
        std::fs::remove_file(&args).unwrap();
    };
    let start = |expected: &str| {
        let reply = ask(&rig.eng, &lead, Request::AgentStart { tree_id: "site".into(), handle: "builder".into() });
        assert!(reply.ok, "{:?}", reply.error);
        until("Codex started with the saved entry", HANG_GUARD_SECS, &|| args.exists() && matches!(rig.state(), AgentState::Idle));
        assert_eq!(std::fs::read_to_string(&args).unwrap(), expected);
    };
    let set = |effort| {
        let r = ask(&rig.eng, &lead, Request::VerbSetEffort { tree_id: "site".into(), handle: "builder".into(), effort });
        let Some(ResponseData::Verb(result)) = r.data else { panic!("{:?}", r.error) };
        assert!(result.supported && !result.applied);
        assert_eq!(rig.agent_view().effort, Some(effort));
    };
    let assist = |handle: &str, effort: &str| {
        ask(
            &rig.eng,
            &lead,
            Request::AgentSetAdvanced {
                tree_id: "site".into(),
                handle: handle.into(),
                keep_going_message: None,
                model: Some("gpt-6.3-astra".into()),
                effort: Some(effort.into()),
                allow_token_pool: None,
                keep_going_after_minutes: None,
                keep_going_in_a_row: None,
                auto_approve_after_secs: None,
                kept_prompt: None,
            },
        )
    };
    until("Codex at rest", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
    rig.draw("working");
    until("Codex at work", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Working));
    set(Effort::Medium);
    assert!(rig.agent_view().restart_pending);
    assert!(rig.all_queued_bytes().is_empty());
    stop();
    start("model_reasoning_effort=\"medium\"");
    stop();
    set(Effort::Ultra);
    start("model_reasoning_effort=\"ultra\"");
    assert!(assist("lead", "low").ok);
    assert!(!assist("builder", "made-up").ok);
    assert!(assist("builder", "persistent").ok);
    assert!(rig.agent_view().restart_pending);
    stop();
    start("model_reasoning_effort=\"persistent\"");
    assert!(assist("builder", "default").ok);
    assert!(rig.agent_view().restart_pending);
    stop();
    start("default");
}

#[test]
fn codex_faster_model_keeps_messages_until_the_picker_closes() {
    for auto_approve in [false, true] {
        let rig = CodexWaitPty::new(CliKind::Codex, auto_approve, faster_model_snapshot(), false);
        until("Codex at its composer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
        rig.draw("drawing");
        until("the watcher saw the picker before its footer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Working | AgentState::WaitingQuestion(_)));
        assert!(matches!(rig.state(), AgentState::Working));
        assert_eq!(rig.all_queued_bytes(), b"");
        rig.draw("menu");
        until("Codex read its shortcut", HANG_GUARD_SECS, &|| !rig.keys().is_empty() && matches!(rig.state(), AgentState::Working));
        assert_eq!(rig.keys(), b"2");
        assert!(matches!(rig.state(), AgentState::Working));
        let receipt = rig.send("Continue the report.");
        assert_eq!(receipt.kept_because, Some(KeptBecause::CodexWaitMenu));
        assert!(kept_ids(&rig.eng, "builder").contains(&receipt.msg_id));
        let queued = rig.eng.db.list_undelivered_inbox("site", "builder").unwrap();
        assert_eq!(queued[0].kept_because, Some(KeptBecause::CodexWaitMenu));
        assert_eq!(rig.keys(), b"2");

        rig.draw("prompt");
        until("the kept message reaches the composer", HANG_GUARD_SECS, &|| rig.keys().contains(&b'\r'));
        let keys = rig.keys();
        assert!(keys.starts_with(b"2") && keys.ends_with(b"\r"), "{keys:?}");
        assert_eq!(keys.iter().filter(|&&key| key == b'\r').count(), 1, "{keys:?}");
        assert!(String::from_utf8_lossy(&keys).contains("Continue the report."));
        assert!(!keys.contains(&0x1b));
        until("dismissal in the agent list", HANG_GUARD_SECS, &|| rig.count() == 1);
        rig.draw("menu");
        until("shortcut for the next picker", HANG_GUARD_SECS, &|| rig.keys().ends_with(b"\r2"));
        rig.draw("prompt");
        until("the second dismissal in the agent list", HANG_GUARD_SECS, &|| rig.count() == 2);
        for kind in [EventKind::QuestionNeeded, EventKind::ApprovalNeeded] {
            assert!(events_of(&rig.eng, kind).is_empty(), "{kind:?}");
        }
        let notices = events_of(&rig.eng, EventKind::DaemonNotice);
        assert!(notices.iter().all(|event| event.payload["conversation_unsure"] == true), "{notices:?}");
    }
}

#[test]
fn codex_faster_model_changed_words_get_no_key() {
    let changed = faster_model_snapshot().replace("handling", "solving");
    let rig = CodexWaitPty::new(CliKind::Codex, true, &changed, false);
    rig.draw("menu");
    until("changed menu left as a question", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::WaitingQuestion(_)) || !rig.keys().is_empty());
    assert_eq!(rig.all_queued_bytes(), b"");
    assert_eq!(rig.count(), 0);
}

/// Codex ignores a pasted answer here. The Return after it would accept
/// the highlighted “Update now” for everyone using this installation.
#[test]
fn only_a_person_at_the_terminal_can_answer_codexs_update_offer() {
    let menu = include_str!("../../../../agent-screen/tests/fixtures/codex-0.177.1-update.txt");
    let narrow = include_str!("../../../../agent-screen/tests/fixtures/codex-0.177.1-update-narrow.txt");
    let short = include_str!("../../../../agent-screen/tests/fixtures/codex-0.177.1-update-short.txt");
    let rig = CodexWaitPty::new(CliKind::Codex, true, menu, false);
    let eng = &rig.eng;
    eng.hold_clock();
    let lead = agent_caller(eng, "site", "lead");
    let dana = person("dana");
    let assist = ask(eng, &lead, Request::AgentSetAssist {
        tree_id: "site".into(), handle: "builder".into(), keep_going: Some(true), auto_approve: None,
        full_permissions: None, keep_going_message: None, account_mcp: None,
    });
    assert!(assist.ok, "{:?}", assist.error);
    rig.draw("offer");
    until("the update picker", HANG_GUARD_SECS, &|| rig.visible(|s| s.contains("Update available")));
    rig.wait_for_redraw_check();
    let AgentState::WaitingQuestion(q) = rig.state() else { panic!("expected the update offer, got {:?}", rig.state()) };
    let answer = || Request::AnswerQuestion { tree_id: "site".into(), handle: "builder".into(), question_id: q.question_id.clone(), answer: "2".into() };
    let esc = || Request::SendKey { tree_id: "site".into(), handle: "builder".into(), key: "esc".into() };
    for request in [
        answer(),
        esc(),
        Request::Approve { tree_id: "site".into(), handle: "builder".into(), approval_id: "old".into(), choice_index: 1, allow_mode_change: false, reason: None },
        Request::SlowMenuAction { tree_id: "site".into(), handle: "builder".into(), keep_waiting: true },
        Request::VerbCompact { tree_id: "site".into(), handle: "builder".into() },
        Request::VerbSetEffort { tree_id: "site".into(), handle: "builder".into(), effort: Effort::High },
    ] {
        let reply = ask(eng, &lead, request);
        assert_eq!(reply.error_code.as_deref(), Some("persons_dialog"), "{reply:?}");
    }
    let refused = ask(eng, &dana, answer());
    assert_eq!(refused.error_code.as_deref(), Some("persons_dialog"), "{refused:?}");
    assert_eq!(q.dialog.as_deref(), Some("codex_update_offer"));
    assert!(q.options.is_empty());
    let receipt = rig.send("Check the totals.");
    assert_eq!(receipt.kept_because, Some(KeptBecause::PersonsDialog));
    for picker in [narrow, short] {
        std::fs::write(rig.dir.join("work/menu"), picker).unwrap();
        rig.draw("offer");
        until("the resized picker", HANG_GUARD_SECS, &|| rig.visible(|s| s.contains("esc skip") && s.contains("› 3.") == (picker == narrow)));
        eng.turn_clock(10_000);
        rig.wait_for_redraw_check();
        assert_eq!(rig.state(), AgentState::WaitingQuestion(q.clone()));
    }
    let view = rig.agent_view();
    assert!(view.auto_approve && view.keep_going && view.auto_answer.is_none());
    assert_eq!(view.state, AgentState::WaitingQuestion(q));
    assert_eq!(events_of(eng, EventKind::QuestionNeeded).len(), 1);
    assert_eq!(rig.all_queued_bytes(), b"");

    let skipped = ask(eng, &dana, esc());
    assert!(skipped.ok, "{:?}", skipped.error);
    until("the kept message reached the prompt", HANG_GUARD_SECS, &|| rig.keys().ends_with(b"\r") && kept_ids(eng, "builder").is_empty());
    let keys = rig.all_queued_bytes();
    assert!(keys.starts_with(b"\x1b"), "{keys:?}");
    assert_eq!(String::from_utf8_lossy(&keys).matches("Check the totals.").count(), 1);
    rig.draw("quote");
    until("the quoted offer over a prompt", HANG_GUARD_SECS, &|| rig.visible(|s| s.contains("Update available") && s.contains("Ask Codex to do anything")));
    rig.wait_for_redraw_check();
    assert_eq!(rig.state(), AgentState::Idle);
    assert_eq!(events_of(eng, EventKind::QuestionNeeded).len(), 1);
}

#[test]
fn codex_rate_limit_keeps_the_model_and_delivers_the_waiting_message() {
    for (auto_approve, menu) in [(false, LIMIT), (true, LIMIT_NO_FOOTER), (false, WRAPPED_LIMIT.split_once("\n---\n").unwrap().1)] {
        let rig = CodexWaitPty::new(CliKind::Codex, auto_approve, menu, false);
        // This fixture leaves menus open until told to close them.
        rig.eng.hold_clock();
        until("Codex at its composer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
        rig.draw("rate-drawing");
        until("the watcher saw the rate-limit menu before choice 3", HANG_GUARD_SECS, &|| !matches!(rig.state(), AgentState::Idle));
        assert!(matches!(rig.state(), AgentState::Working), "{:?}", rig.state());
        let first = rig.send("Continue the report.");
        assert_eq!(first.kept_because, Some(KeptBecause::CodexWaitMenu));
        assert_eq!(rig.all_queued_bytes(), b"");

        for answers in 1..=2 {
            rig.draw("menu");
            until("the rate-limit shortcut reached Codex", HANG_GUARD_SECS, &|| rig.keys().last() == Some(&b'2'));
            if answers == 1 {
                assert_eq!(rig.keys(), b"2");
            }
            let receipt = rig.send("Check the totals too.");
            assert_eq!(receipt.kept_because, Some(KeptBecause::CodexWaitMenu));
            assert_eq!(rig.all_queued_bytes().last(), Some(&b'2'));
            rig.draw("prompt");
            until("the rate-limit choice was recorded in Activity", HANG_GUARD_SECS, &|| rig.rate_limit_notices("kept_model") == answers);
            until("the held messages reached the composer", HANG_GUARD_SECS, &|| rig.keys().ends_with(b"\r") && kept_ids(&rig.eng, "builder").is_empty());
            turned_until(&rig.eng, "the watcher confirmed delivery of the held messages", &|| {
                events_of(&rig.eng, EventKind::MessageGiven)
                    .iter()
                    .filter_map(|event| event.payload["msg_ids"].as_array())
                    .any(|ids| ids.iter().any(|id| id.as_str() == Some(&receipt.msg_id)) && (answers == 2 || ids.iter().any(|id| id.as_str() == Some(&first.msg_id))))
            });
        }
        let keys = rig.keys();
        let written = String::from_utf8_lossy(&keys);
        assert!(written.starts_with('2') && written.contains("\r2"), "{written:?}");
        assert_eq!(written.matches("Continue the report.").count(), 1, "{written:?}");
        assert_eq!(written.matches("Check the totals too.").count(), 2, "{written:?}");
        assert_eq!(keys.iter().filter(|&&key| key == b'\r').count(), 2, "{keys:?}");
        assert!(events_of(&rig.eng, EventKind::QuestionNeeded).is_empty());
        assert_eq!(rig.count(), 0);
        assert_eq!(rig.rate_limit_count(), 2);
        let reply = ask(
            &rig.eng,
            &person("dana"),
            Request::ActivityList {
                tree_id: "site".into(),
                kinds: vec![olo_armada_proto::activity::ActivityKind::Agent],
                archived: false,
                before_seq: None,
                limit: 0,
                news_after: None,
                sort: None,
                skip: 0,
            },
        );
        let Some(ResponseData::Activity(page)) = reply.data else { panic!("expected Activity: {:?}", reply.error) };
        let notices = events_of(&rig.eng, EventKind::DaemonNotice);
        let confirmed = notices.iter().filter(|event| event.payload["codex_rate_limit_menu"] == "kept_model");
        assert_eq!(confirmed.filter(|event| page.items.iter().any(|item| item.seq == event.seq)).count(), 2);
    }
}

#[test]
fn a_rate_limit_menu_quoted_in_codex_output_is_neither_answered_nor_raised() {
    let diff = format!("• Ran git diff\n  └ diff --git a/menu.txt b/menu.txt\n    +{}", LIMIT_NO_FOOTER.trim().replace('\n', "\n    +"));
    for quote in [diff, format!("• The test printed this menu:\n{LIMIT_NO_FOOTER}")] {
        let rig = CodexWaitPty::new(CliKind::Codex, true, &quote, false);
        rig.draw("working");
        until("Codex at work before its output", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Working));
        rig.draw("quote");
        until("the watcher read the output and composer", HANG_GUARD_SECS, &|| !matches!(rig.state(), AgentState::Working) || !rig.keys().is_empty());
        assert!(rig.visible(|screen| screen.contains("Approaching rate limits") && screen.contains("Ask Codex to do anything")));
        assert_eq!(rig.state(), AgentState::Idle);
        assert_eq!(rig.all_queued_bytes(), b"");
        assert!(events_of(&rig.eng, EventKind::QuestionNeeded).is_empty());
        assert_eq!(rig.rate_limit_count(), 0);
    }
}

#[test]
fn codex_rate_limit_changed_choice_waits_for_terminal_input() {
    let changed = LIMIT.replace("2. Keep current model", "2. Keep current model and hide future reminders");
    let rig = CodexWaitPty::new(CliKind::Codex, true, &changed, false);
    rig.eng.hold_clock();
    rig.draw("menu");
    rig.check_persons_rate_limit_question("changed", b"");
    assert_eq!(rig.send("Continue when ready.").kept_because, Some(KeptBecause::CodexWaitMenu));
    assert_eq!(rig.all_queued_bytes(), b"");
    let person_key = ask(
        &rig.eng,
        &person("dana"),
        Request::PtyInput { tree_id: "site".into(), handle: "builder".into(), bytes: b"2".to_vec(), writer: None, seq: 0, typed: true, pty_id: None, keys: Vec::new() },
    );
    assert!(person_key.ok, "{:?}", person_key.error);
    assert_eq!(rig.all_queued_bytes(), b"2");
    rig.draw("working");
    until("the question cleared when Codex resumed work", HANG_GUARD_SECS, &|| rig.state() == AgentState::Working);
    assert_eq!(rig.all_queued_bytes(), b"2");
}

#[test]
fn codex_rate_limit_unverified_shortcut_waits_for_terminal_input() {
    let rig = CodexWaitPty::new(CliKind::Codex, true, LIMIT, true);
    rig.eng.hold_clock();
    rig.draw("menu");
    rig.check_persons_rate_limit_question("unverified_keys", b"");
    rig.draw("prompt");
    until("the question cleared when Codex returned to its prompt", HANG_GUARD_SECS, &|| rig.state() == AgentState::Idle);
}

#[test]
fn codex_rate_limit_menu_that_stays_or_redraws_gets_one_key() {
    let rig = CodexWaitPty::new(CliKind::Codex, true, LIMIT, false);
    rig.eng.hold_clock();
    rig.draw("menu");
    until("the watcher answered the rate-limit menu", HANG_GUARD_SECS, &|| !rig.keys().is_empty() || matches!(rig.state(), AgentState::WaitingQuestion(_)));
    assert_eq!(rig.keys(), b"2");
    // Draw the same menu with the selection moved, as a redraw would.
    let redrawn = LIMIT.replace("› 1.", "  1.").replace("  2.", "› 2.");
    std::fs::write(rig.dir.join("work/menu"), redrawn).unwrap();
    rig.draw("menu");
    until("the rate-limit menu was redrawn", HANG_GUARD_SECS, &|| rig.visible(|screen| screen.contains("› 2. Keep current model")));
    turned_until(&rig.eng, "the menu stayed open after the shortcut", &|| rig.rate_limit_notices("still_open") > 0);
    rig.check_persons_rate_limit_question("still_open", b"2");
    rig.draw("prompt");
    until("the question cleared when Codex took the shortcut late", HANG_GUARD_SECS, &|| rig.state() == AgentState::Idle);
    assert_eq!(rig.all_queued_bytes(), b"2");
    assert_eq!(rig.rate_limit_notices("kept_model"), 0);
}

#[test]
fn codex_faster_model_menu_on_another_harness_gets_no_key() {
    for codex_menu in [faster_model_snapshot(), LIMIT] {
        let menu = format!("· Simmering… (0s · ↓ 23 tokens · thinking)\n\n{codex_menu}");
        let rig = CodexWaitPty::new(CliKind::Claude, true, &menu, false);
        until("Claude at its own composer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
        rig.draw("menu");
        until("the watcher read Claude's menu words", HANG_GUARD_SECS, &|| !matches!(rig.state(), AgentState::Idle));
        assert_eq!(rig.all_queued_bytes(), b"");
        assert_eq!(rig.count(), 0);
        assert_eq!(rig.rate_limit_notices("kept_model"), 0);
    }
}

#[test]
fn codex_faster_model_custom_keys_stay_with_the_person() {
    for custom_at_start in [true, false] {
        let rig = CodexWaitPty::new(CliKind::Codex, true, faster_model_snapshot(), custom_at_start);
        until("Codex at its composer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
        if !custom_at_start {
            std::fs::write(rig.dir.join("codex/config.toml"), REMAP_ACCEPT).unwrap();
        }
        rig.draw("menu");
        until("the picker holds input with custom keys", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Working));
        assert_eq!(rig.send("Wait at this picker.").kept_because, Some(KeptBecause::CodexWaitMenu));
        assert_eq!(rig.all_queued_bytes(), b"");
    }
}

#[test]
fn codex_faster_model_one_stray_digit_is_erased_if_the_picker_closed() {
    let rig = CodexWaitPty::new(CliKind::Codex, true, faster_model_snapshot(), false);
    until("Codex at its empty composer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
    rig.close_picker_before_reading_key("race");
    until("Codex processed Backspace and redrew its empty composer", HANG_GUARD_SECS, &|| {
        rig.keys().len() >= 2 && std::fs::read(rig.dir.join("work/composer")).is_ok_and(|draft| draft.is_empty()) && rig.visible(|screen| screen.contains("Ask Codex to do anything"))
    });
    assert_eq!(rig.keys(), b"2\x7f");
    assert_eq!(rig.count(), 0);
}

#[test]
fn codex_faster_model_leaves_the_composer_after_a_persons_key() {
    let rig = CodexWaitPty::new(CliKind::Codex, false, faster_model_snapshot(), false);
    until("Codex at its empty composer", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle));
    rig.close_picker_before_reading_key("race-held");
    until("Codex read its shortcut", HANG_GUARD_SECS, &|| rig.keys() == b"2");
    // The queue has drained, but the empty frame still predates the read.
    rig.wait_for_redraw_check();
    assert_eq!(rig.count(), 0);
    // Right at the end of a draft leaves its cells and cursor unchanged.
    let right = b"\x1b[C";
    let pressed = ask(
        &rig.eng,
        &person("dana"),
        Request::PtyInput { tree_id: "site".into(), handle: "builder".into(), bytes: right.to_vec(), writer: Some("test-writer".into()), seq: 1, typed: true, pty_id: None, keys: Vec::new() },
    );
    assert!(pressed.ok, "{:?}", pressed.error);
    until("Codex received Dana's key", HANG_GUARD_SECS, &|| rig.keys().len() > 1);
    rig.draw("prompt");
    until("watcher saw the composer with a draft", HANG_GUARD_SECS, &|| matches!(rig.state(), AgentState::Idle) && rig.visible(|screen| screen.contains("› 2")));
    assert_eq!(rig.keys(), b"2\x1b[C");
    assert_eq!(std::fs::read(rig.dir.join("work/composer")).unwrap(), b"2");
    assert_eq!(rig.count(), 0);
}
