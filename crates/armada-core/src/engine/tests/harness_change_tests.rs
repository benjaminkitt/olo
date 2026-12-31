use super::*;
use olo_armada_proto::harness_change::{HandoverChoice, HarnessChoice, HarnessEffort, HarnessPreview};
use olo_armada_proto::{ConversationChange, ConversationUnsure};
use std::path::Path;

mod run_lifecycle;

const RECORDED: &str = "recorded-conversation";
const REPORTED: &str = "reported-conversation";

fn operator(eng: &ArmadaEngine, request: Request) -> RpcReply {
    eng.handle(RpcEnvelope { id: 1, caller: CallerContext::operator(), request })
}

/// Stop any stand-in still running if a test assertion fails.
struct StopFixture<'a>(&'a ArmadaEngine);

impl Drop for StopFixture<'_> {
    fn drop(&mut self) {
        for handle in ["b-1", "fork-one"] {
            if self.0.ptys.get("site", handle).is_some() {
                let _ = operator(self.0, Request::AgentStop { tree_id: "site".into(), handle: handle.into(), tree_subtree: false });
            }
        }
    }
}

fn create_read_only_branch(eng: &ArmadaEngine, handle: &str) {
    let reply = operator(eng, Request::AgentFork { tree_id: "site".into(), handle: "b-1".into(), new_handle: Some(handle.into()) });
    assert!(reply.ok, "{reply:?}");
}

fn current(eng: &ArmadaEngine, id: &str) {
    eng.db
        .update_agent("site", "b-1", |agent| {
            agent.lineage.conversation_id = Some(id.into());
            agent.lineage.conversation_cli = Some(agent.manifest.cli);
        })
        .unwrap();
}

fn claude_record(eng: &ArmadaEngine, work: &Path, id: &str) {
    let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Review the work\"}}\n").unwrap();
}

/// b-1's run, as the watch takes it before it looks for what the run holds open.
fn run_of(eng: &ArmadaEngine) -> Option<crate::engine::follow::ReportRun> {
    let session = eng.ptys.get("site", "b-1")?;
    eng.report_run(&eng.db.get_agent("site", "b-1").unwrap(), session.run)
}

/// Half a `/branch` of RECORDED into REPORTED held for b-1's run, heard at `at`: its harness's
/// `SessionStart`, its `SessionEnd` not come yet.
fn hold_branch(eng: &ArmadaEngine, at: Instant) {
    let fork = fork_heard(eng, at);
    eng.with_run(&("site".to_owned(), "b-1".to_owned()), |marks| marks.branch = Some(fork));
}

/// What [`hold_branch`] holds, of b-1's live run.
fn fork_heard(eng: &ArmadaEngine, at: Instant) -> crate::engine::follow::Branch {
    let agent = eng.db.get_agent("site", "b-1").unwrap();
    let run = run_of(eng).unwrap();
    crate::engine::follow::Branch::Forked {
        from: Some(RECORDED.into()),
        to: REPORTED.into(),
        harness: 0,
        at,
        agent_id: agent.agent_id,
        cli: CliKind::Claude,
        since: run.since,
        pty_id: run.pty_id,
        conversation_since_ms: agent.lineage.conversation_since_ms,
        why: None,
        paired: false,
    }
}

/// b-1's program ends, its terminal still registered.
fn ends_by_itself(eng: &ArmadaEngine) {
    let session = eng.ptys.get("site", "b-1").unwrap();
    session.terminate(Duration::ZERO);
    until("its terminal has ended", 30, &|| !session.is_alive());
}

/// `ids` as b-1's run holds them open, each by its record where one is found.
fn held_open(eng: &ArmadaEngine, ids: &[&str]) -> Vec<crate::conversations::HeldConversation> {
    let manifest = eng.db.get_agent("site", "b-1").unwrap().manifest;
    let record = |id: &str| crate::harness::probe_conversation(manifest.cli, &eng.store_of(&manifest), &manifest.cwd, id).transcript_path.unwrap_or_default();
    ids.iter().map(|id| crate::conversations::HeldConversation::at(id, record(id))).collect()
}

/// What a run of `agent`, Codex's, would hold open were this test's process it.
fn held_here(eng: &ArmadaEngine, agent: &StoredAgent) -> Vec<crate::conversations::HeldConversation> {
    let recorded = agent.lineage.conversation_id.as_deref();
    crate::conversations::held_now(CliKind::Codex, &eng.store_of(&agent.manifest), &agent.manifest.cwd, &[std::process::id()], recorded).unwrap()
}

/// A stand-in that runs as `claude` and keeps the arguments of its last start in `argv`.
const NAMED_CLAUDE: &str = r#"[ -n "$OLO_FAKE_AS" ] || OLO_FAKE_AS=1 exec -a claude /bin/sh "$0" "$@"
printf '%s\n' "$@" > argv.tmp
mv argv.tmp argv
while :; do sleep 1; done"#;

/// Claude Code's record of REPORTED, a `/branch` of RECORDED.
fn claude_branch_record(eng: &ArmadaEngine, work: &Path) {
    let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), REPORTED);
    std::fs::write(path, format!("{}\n", serde_json::json!({"type":"user","message":{"role":"user","content":"Review"},"forkedFrom":{"sessionId":RECORDED}}))).unwrap();
}

/// `b-1`'s present run asking on its own socket, its `claude` the process that asks.
fn harness_caller(eng: &Arc<ArmadaEngine>) -> CallerContext {
    let key = ("site".to_owned(), "b-1".to_owned());
    until("its start is saved", 30, &|| eng.with_run(&key, |marks| marks.settled()));
    harness_of_run(eng)
}

/// [`harness_caller`], whether its start is saved yet or not.
fn harness_of_run(eng: &Arc<ArmadaEngine>) -> CallerContext {
    let harness = || eng.ptys.get("site", "b-1").and_then(|session| process_below(session.pid, "claude"));
    until("its harness is running", 30, &|| harness().is_some());
    CallerContext { peer_pid: harness(), verified_from_socket: true, ..agent_caller(eng, "site", "b-1") }
}

fn hooked(eng: &ArmadaEngine, caller: &CallerContext, harness: CliKind, report: serde_json::Value) {
    let reply = eng.handle(RpcEnvelope { id: 9, caller: caller.clone(), request: Request::AgentHook { harness, report } });
    assert!(reply.ok, "{reply:?}");
}

/// A pause for one of the engine's test hooks: it says it was reached, then waits to be let go.
fn pause() -> (Box<dyn FnOnce() + Send>, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (arrived, arrival) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let held = Box::new(move || {
        arrived.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(60)).unwrap();
    });
    (held, arrival, release)
}

const REACHED_WITHIN: Duration = Duration::from_secs(60);

/// Every change of b-1's record is refused until [`allow_saves`].
fn refuse_saves(eng: &ArmadaEngine) {
    let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
    sql.execute_batch("CREATE TRIGGER refuse_saves BEFORE UPDATE ON agents WHEN NEW.handle = 'b-1' BEGIN SELECT RAISE(ABORT, 'failed save'); END;").unwrap();
}

fn allow_saves(db: &Path) {
    rusqlite::Connection::open(db).unwrap().execute_batch("DROP TRIGGER IF EXISTS refuse_saves").unwrap();
}

/// [`refuse_saves`], until a start on this thread would resume: one that goes on is saved.
fn refuse_saves_until_resumed(eng: &ArmadaEngine) {
    refuse_saves(eng);
    let db = eng.db.path().to_path_buf();
    BEFORE_RESUME_PUBLICATION.with(|hook| *hook.borrow_mut() = Some(Box::new(move || allow_saves(&db))));
}

fn choose(eng: &ArmadaEngine, handle: &str, id: Option<&str>) -> RpcReply {
    operator(eng, Request::SessionUse { tree_id: "site".into(), handle: handle.into(), conversation_id: id.map(str::to_owned), conversation_cli: None })
}

/// `fork-one`, an agent of its own in `b-1`'s folder, stopped and in no conversation.
fn neighbour(eng: &ArmadaEngine, cli: CliKind, work: &Path) {
    let mut manifest = AgentManifest::minimal("site", "fork-one", cli, work.to_string_lossy());
    manifest.policy.allow_token_pool = false;
    let made = operator(eng, Request::AgentUpsert { manifest, start_now: false });
    assert!(made.ok, "{made:?}");
}

/// `fork-one`'s entry names `id`, and its lineage names no conversation yet.
fn named_by_entry_alone(eng: &ArmadaEngine, id: &str) {
    eng.db
        .update_agent("site", "fork-one", |agent| {
            agent.manifest.conversation_id = Some(id.into());
            agent.lineage.conversation_id = None;
        })
        .unwrap();
}

#[test]
fn harness_change_inherited_forks_do_not_own_the_parent_conversation() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    current(&eng, REPORTED);
    create_read_only_branch(&eng, "fork-one");
    create_read_only_branch(&eng, "fork-two");
    current(&eng, RECORDED);
    let started = start(&eng, "b-1");
    assert!(started.ok, "{started:?}");
    let parent = eng.db.get_agent("site", "b-1").unwrap();
    let followed = eng.held_at_turn_end(&parent, &held_open(&eng, &[REPORTED]), None, &run_of(&eng).unwrap()).unwrap();
    assert!(followed.lineage.unsure.is_none(), "{:?}", followed.lineage.unsure);
    assert_eq!(followed.lineage.conversation_id.as_deref(), Some(REPORTED));
    stop(&eng, "b-1");
    let choose = || operator(&eng, Request::SessionUse { tree_id: "site".into(), handle: "b-1".into(), conversation_id: Some(REPORTED.into()), conversation_cli: Some(CliKind::Claude) });
    assert!(choose().ok);
    eng.db.update_agent("site", "fork-one", |agent| agent.lineage.read_only_fork = false).unwrap();
    assert_eq!(choose().error_code.as_deref(), Some("not_its_conversation"));
}

#[test]
fn harness_change_inherited_fork_cannot_resume_a_live_conversation() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "printf 'Ready\\n'; exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    create_read_only_branch(&eng, "fork-one");
    let start = |handle: &str| operator(&eng, Request::AgentStart { tree_id: "site".into(), handle: handle.into() });
    let stop = |handle: &str| operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: handle.into(), tree_subtree: false });
    let parent = start("b-1");
    assert!(parent.ok, "{parent:?}");
    let refused = start("fork-one");
    // Clean up both stand-ins even when the assertion fails on the old daemon.
    let _ = stop("fork-one");
    let _ = stop("b-1");
    assert!(!refused.ok, "a second harness resumed the same conversation: {refused:?}");
    let fork = start("fork-one");
    assert!(fork.ok, "{fork:?}");
    let refused = start("b-1");
    let _ = stop("b-1");
    let _ = stop("fork-one");
    assert!(!refused.ok, "the parent resumed while its fork was writing: {refused:?}");
}

fn agy_record(eng: &ArmadaEngine, dir: &Path, work: &Path, id: &str, transcript: bool) {
    let agent = eng.db.get_agent("site", "b-1").unwrap();
    let store = eng.store_of(&agent.manifest);
    crate::conversations::tests::agy_conversation(&store.agy(), id, &[work], &dir.join(format!("staging-{id}")));
    if transcript {
        let path = store.agy_log(id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{{\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-22T00:00:00Z\",\"content\":\"Review {id}\"}}\n")).unwrap();
    }
}

fn preview_to_claude(eng: &ArmadaEngine) -> (HarnessChoice, HarnessPreview) {
    let choice = HarnessChoice { cli: CliKind::Claude, model: None, effort: HarnessEffort::Default };
    let preview = operator(eng, Request::AgentHarnessPreview { tree_id: "site".into(), handle: "b-1".into(), choice: choice.clone() });
    let Some(ResponseData::HarnessPreview(confirmed)) = preview.data else { panic!("{preview:?}") };
    (choice, confirmed)
}

fn confirm_claude(eng: &ArmadaEngine, choice: HarnessChoice, confirmed: HarnessPreview, handover: Option<HandoverChoice>) -> RpcReply {
    operator(eng, Request::harness_change("site".into(), "b-1".into(), choice, confirmed, false, handover))
}

fn change_to_claude(eng: &ArmadaEngine) -> RpcReply {
    let (choice, confirmed) = preview_to_claude(eng);
    confirm_claude(eng, choice, confirmed, None)
}

fn prepare_agy(eng: &Arc<ArmadaEngine>, dir: &Path) -> PathBuf {
    let work = with_fake_claude(eng, dir, "printf 'Ready\\n'; exec sleep 3600", Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Antigravity, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Antigravity).unwrap();
    current(eng, RECORDED);
    work
}

#[test]
fn harness_change_unsure_agy_with_forks_can_start_fresh() {
    for running in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = prepare_agy(&eng, &dir);
        agy_record(&eng, &dir, &work, RECORDED, true);
        agy_record(&eng, &dir, &work, REPORTED, true);
        create_read_only_branch(&eng, "fork-one");
        if running {
            let reply = operator(&eng, Request::AgentStart { tree_id: "site".into(), handle: "b-1".into() });
            assert!(reply.ok, "{reply:?}");
        }
        eng.db
            .update_agent("site", "b-1", |agent| {
                agent.lineage.unsure = Some(ConversationUnsure { reported: Some(REPORTED.into()), at_ms: now_ms(), why: "ambiguous report".into(), passed_over: false });
            })
            .unwrap();
        let changed = change_to_claude(&eng);
        assert!(changed.ok, "{changed:?}");
        let new = eng.db.get_agent("site", "b-1").unwrap();
        assert_eq!(new.manifest.cli, CliKind::Claude);
        assert!(new.lineage.unsure.is_none());
        for id in [RECORDED, REPORTED] {
            let entry = new.lineage.left.iter().find(|entry| entry.id == id).unwrap();
            assert!(entry.transcript_path.is_some());
            assert!(entry.plain_copy.is_none());
        }
        assert!(operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false }).ok);
    }
}

#[test]
fn harness_change_reads_a_claimed_agy_transcript() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, true);
    create_read_only_branch(&eng, "fork-one");
    eng.db.update_agent("site", "fork-one", |agent| agent.lineage.read_only_fork = false).unwrap();
    let changed = change_to_claude(&eng);
    assert!(changed.ok, "{changed:?}");
    let new = eng.db.get_agent("site", "b-1").unwrap();
    assert!(new.lineage.left.iter().any(|entry| entry.id == RECORDED && entry.plain_copy.is_some()));
    assert!(operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false }).ok);
}

#[test]
fn harness_change_without_readable_agy_transcript() {
    for (db_only, fresh_unconfirmed) in [(true, false), (false, false), (false, true)] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = prepare_agy(&eng, &dir);
        if db_only {
            agy_record(&eng, &dir, &work, RECORDED, false);
        }
        eng.db.update_agent("site", "b-1", |agent| agent.lineage.fresh_unconfirmed = fresh_unconfirmed).unwrap();
        let changed = change_to_claude(&eng);
        assert!(changed.ok, "{changed:?}");
        let new = eng.db.get_agent("site", "b-1").unwrap();
        assert_eq!(new.manifest.cli, CliKind::Claude);
        assert!(new.lineage.left.iter().all(|entry| entry.plain_copy.is_none()));
        assert!(operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false }).ok);
    }
}

#[test]
fn harness_change_explicit_reported_and_old_client_default() {
    for old_client in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = prepare_agy(&eng, &dir);
        agy_record(&eng, &dir, &work, RECORDED, true);
        agy_record(&eng, &dir, &work, REPORTED, true);
        eng.db
            .update_agent("site", "b-1", |agent| {
                agent.lineage.unsure = Some(ConversationUnsure { reported: Some(REPORTED.into()), at_ms: now_ms(), why: "ambiguous report".into(), passed_over: false });
            })
            .unwrap();
        let (choice, mut confirmed) = preview_to_claude(&eng);
        let offered = confirmed.handover.as_ref().unwrap();
        assert_eq!(offered.default_choice(), HandoverChoice::Fresh);
        assert_eq!(offered.readable_id(HandoverChoice::Recorded), Some(RECORDED));
        assert_eq!(offered.readable_id(HandoverChoice::Reported), Some(REPORTED));
        if old_client {
            confirmed.handover = None;
        }
        let changed = confirm_claude(&eng, choice, confirmed, (!old_client).then_some(HandoverChoice::Reported));
        assert!(changed.ok, "{changed:?}");
        let new = eng.db.get_agent("site", "b-1").unwrap();
        assert!(new.lineage.unsure.is_none());
        let recorded = new.lineage.left.iter().find(|left| left.id == RECORDED).unwrap();
        let reported = new.lineage.left.iter().find(|left| left.id == REPORTED).unwrap();
        assert!(recorded.plain_copy.is_none());
        if old_client {
            assert!(reported.plain_copy.is_none());
        } else {
            let plain = std::fs::read_to_string(reported.plain_copy.as_ref().unwrap()).unwrap();
            assert!(plain.contains(&format!("Review {REPORTED}")), "{plain}");
            assert!(!plain.contains(RECORDED), "{plain}");
        }
        assert!(operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false }).ok);
    }
}

#[test]
fn harness_change_refuses_unowned_and_changed_candidates_without_stopping() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, true);
    let foreign = dir.join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    agy_record(&eng, &dir, &foreign, REPORTED, true);
    eng.db
        .update_agent("site", "b-1", |agent| {
            agent.lineage.unsure = Some(ConversationUnsure { reported: Some(REPORTED.into()), at_ms: now_ms(), why: "ambiguous report".into(), passed_over: false });
        })
        .unwrap();
    let (choice, confirmed) = preview_to_claude(&eng);
    let offered = confirmed.handover.as_ref().unwrap();
    assert_eq!(offered.readable_id(HandoverChoice::Recorded), Some(RECORDED));
    assert_eq!(offered.readable_id(HandoverChoice::Reported), None);
    let denied = confirm_claude(&eng, choice.clone(), confirmed.clone(), Some(HandoverChoice::Reported));
    assert_eq!(denied.error_code.as_deref(), Some("handover_choice"));
    current(&eng, "changed-record");
    let denied = confirm_claude(&eng, choice, confirmed, Some(HandoverChoice::Recorded));
    assert_eq!(denied.error_code.as_deref(), Some("harness_preview_changed"));
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().manifest.cli, CliKind::Antigravity);
    current(&eng, RECORDED);
    let changed = change_to_claude(&eng);
    assert!(changed.ok, "{changed:?}");
    let new = eng.db.get_agent("site", "b-1").unwrap();
    assert!(new.lineage.left.iter().all(|left| left.id != REPORTED));
    assert!(operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false }).ok);
}

thread_local! {
    static BEFORE_RESUME_PUBLICATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

pub(in crate::engine) fn pause_before_resume_publication() {
    BEFORE_RESUME_PUBLICATION.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
}

#[test]
fn harness_change_competing_conversation_starts_are_serialized() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "printf 'Ready\n'; exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    create_read_only_branch(&eng, "fork-one");
    let (admitted, ready) = std::sync::mpsc::channel();
    let (continue_start, paused) = std::sync::mpsc::channel();
    let (first, second) = std::thread::scope(|scope| {
        let engine = &eng;
        let first = scope.spawn(move || {
            BEFORE_RESUME_PUBLICATION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    admitted.send(()).unwrap();
                    let _ = paused.recv_timeout(Duration::from_secs(60));
                }));
            });
            start(engine, "b-1")
        });
        ready.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(eng.ptys.get("site", "b-1").is_none(), "first PTY published too soon");
        let second = start(&eng, "fork-one");
        continue_start.send(()).unwrap();
        (first.join().unwrap(), second)
    });
    assert_eq!(second.error_code.as_deref(), Some("conversation_in_use"), "{second:?}");
    assert!(first.ok, "{first:?}");
}

#[test]
fn harness_change_preview_detects_an_unheard_claude_clear() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "printf 'Ready\n'; exec sleep 3600", Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Pi, dir.join("fake-claude"));
    claude_record(&eng, &work, RECORDED);
    let reported = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), REPORTED);
    std::fs::write(reported, format!("{{\"type\":\"derived-from\",\"sessions\":[{{\"id\":\"{RECORDED}\",\"via\":\"clear\"}}]}}\n")).unwrap();
    current(&eng, RECORDED);
    eng.db.update_agent("site", "b-1", |agent| agent.lineage.conversation_since_ms = Some(0)).unwrap();
    let choice = HarnessChoice { cli: CliKind::Pi, model: None, effort: HarnessEffort::Default };
    let reply = operator(&eng, Request::AgentHarnessPreview { tree_id: "site".into(), handle: "b-1".into(), choice: choice.clone() });
    let Some(ResponseData::HarnessPreview(confirmed)) = reply.data else { panic!("{reply:?}") };
    let offered = confirmed.handover.as_ref().unwrap();
    assert_eq!(offered.default_choice(), HandoverChoice::Fresh);
    assert_eq!(offered.readable_id(HandoverChoice::Reported), Some(REPORTED));
    assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.unsure.is_none(), "preview changed the record");
    let changed = operator(&eng, Request::AgentHarnessChange { tree_id: "site".into(), handle: "b-1".into(), choice, confirmed, restart_now: false });
    assert!(changed.ok, "{changed:?}");
    let new = eng.db.get_agent("site", "b-1").unwrap();
    for id in [RECORDED, REPORTED] {
        assert!(new.lineage.left.iter().any(|left| left.id == id && left.plain_copy.is_none()));
    }
    assert!(operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false }).ok);
}

#[test]
fn harness_change_waiting_start_reserves_the_conversation() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "printf 'Ready\n'; exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    create_read_only_branch(&eng, "fork-one");
    let key = ("site".to_owned(), "b-1".to_owned());
    let waiting = StartWaiting {
        pending: eng.pending_start().unwrap(),
        ticket: 1,
        wait: olo_armada_proto::StartWait { at_ms: now_ms() + 60_000, why: "waiting for its harness".into() },
        was: AgentState::Stopped,
    };
    eng.start_waits.lock().unwrap().insert(key.clone(), waiting);
    let refused = operator(&eng, Request::AgentStart { tree_id: "site".into(), handle: "fork-one".into() });
    eng.start_waits.lock().unwrap().remove(&key);
    let _ = operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "fork-one".into(), tree_subtree: false });
    assert_eq!(refused.error_code.as_deref(), Some("conversation_in_use"));
}

#[test]
fn harness_change_unreadable_transcript_defaults_to_fresh() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, false);
    let old = eng.db.get_agent("site", "b-1").unwrap();
    let log = eng.store_of(&old.manifest).agy_log(RECORDED);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let other = dir.join("other-record");
    std::fs::write(&other, "a transcript the resolver must not follow").unwrap();
    std::os::unix::fs::symlink(other, log).unwrap();
    let (choice, confirmed) = preview_to_claude(&eng);
    let offered = confirmed.handover.as_ref().unwrap();
    assert_eq!(offered.readable_id(HandoverChoice::Recorded), None);
    assert_eq!(offered.default_choice(), HandoverChoice::Fresh);
    let changed = confirm_claude(&eng, choice, confirmed, None);
    assert!(changed.ok, "{changed:?}");
    let new = eng.db.get_agent("site", "b-1").unwrap();
    assert!(new.lineage.left.iter().all(|left| left.plain_copy.is_none()));
    assert!(operator(&eng, Request::AgentStop { tree_id: "site".into(), handle: "b-1".into(), tree_subtree: false }).ok);
}

fn start(eng: &ArmadaEngine, handle: &str) -> RpcReply {
    operator(eng, Request::AgentStart { tree_id: "site".into(), handle: handle.into() })
}

fn stop(eng: &ArmadaEngine, handle: &str) {
    assert!(operator(eng, Request::AgentStop { tree_id: "site".into(), handle: handle.into(), tree_subtree: false }).ok);
}

#[test]
fn harness_fix1_reported_live_id_refuses_another_resume() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    current(&eng, REPORTED);
    create_read_only_branch(&eng, "fork-one");
    eng.db.update_agent("site", "fork-one", |agent| agent.lineage.read_only_fork = false).unwrap();
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    let parent = eng.db.get_agent("site", "b-1").unwrap();
    let unsure = eng.held_at_turn_end(&parent, &held_open(&eng, &[REPORTED]), None, &run_of(&eng).unwrap()).unwrap();
    assert_eq!(unsure.lineage.unsure.unwrap().reported.as_deref(), Some(REPORTED));
    let refused = start(&eng, "fork-one");
    stop(&eng, "b-1");
    assert_eq!(refused.error_code.as_deref(), Some("conversation_in_use"), "{refused:?}");
    assert!(start(&eng, "fork-one").ok);
}

#[test]
fn harness_fix1_live_inherited_fork_claims_its_written_conversation() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    current(&eng, REPORTED);
    create_read_only_branch(&eng, "fork-one");
    current(&eng, RECORDED);
    assert!(start(&eng, "fork-one").ok);
    assert!(start(&eng, "b-1").ok);
    let parent = eng.db.get_agent("site", "b-1").unwrap();
    let observed = eng.held_at_turn_end(&parent, &held_open(&eng, &[REPORTED]), None, &run_of(&eng).unwrap()).unwrap();
    assert_eq!(observed.lineage.conversation_id.as_deref(), Some(RECORDED));
    assert_eq!(observed.lineage.unsure.unwrap().reported.as_deref(), Some(REPORTED));
    stop(&eng, "fork-one");
    let parent = eng.db.get_agent("site", "b-1").unwrap();
    let followed = eng.held_at_turn_end(&parent, &held_open(&eng, &[REPORTED]), None, &run_of(&eng).unwrap()).unwrap();
    assert_eq!(followed.lineage.conversation_id.as_deref(), Some(REPORTED));
    assert!(followed.lineage.unsure.is_none());
}

fn codex_record(eng: &ArmadaEngine, work: &Path, id: &str) -> PathBuf {
    let agent = eng.db.get_agent("site", "b-1").unwrap();
    let path = eng.store_of(&agent.manifest).codex_sessions().join(format!("rollout-2026-12-23T00-00-00-{id}.jsonl"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("{}\n", serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":work}}))).unwrap();
    path
}

#[test]
fn harness_fix1_failed_wait_save_does_not_hold_a_conversation() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "if [ \"$1\" = --help ]; then exit 0; fi; exec sleep 3600", Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    codex_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    create_read_only_branch(&eng, "fork-one");
    let caller = CallerContext::operator();
    let actor = eng.actor_of(&caller, None);
    let stored = eng.db.get_agent("site", "b-1").unwrap();
    let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
    sql.execute_batch("CREATE TRIGGER fail_wait BEFORE UPDATE ON agents WHEN NEW.handle = 'b-1' BEGIN SELECT RAISE(ABORT, 'failed save'); END;").unwrap();
    let failed = eng.start_after_shared_server(stored, Duration::from_secs(60), &caller, None, &actor, None);
    sql.execute_batch("DROP TRIGGER fail_wait").unwrap();
    assert!(failed.is_err());
    let resumed = start(&eng, "fork-one");
    assert!(resumed.ok, "{resumed:?}");
}

fn use_recorded(eng: &ArmadaEngine) {
    assert!(operator(eng, Request::SessionUse { tree_id: "site".into(), handle: "b-1".into(), conversation_id: Some(RECORDED.into()), conversation_cli: Some(CliKind::Claude) }).ok);
}

#[test]
fn harness_fix1_followed_record_does_not_resume_superseded_manifest_after_folder_move() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    use_recorded(&eng);
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    hooked(&eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"startup","session_id":RECORDED}));
    hooked(&eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"resume","session_id":REPORTED}));
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
    stop(&eng, "b-1");
    let other = dir.join("moved");
    std::fs::create_dir(&other).unwrap();
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cwd = other.to_string_lossy().into_owned()).unwrap();
    let result = start(&eng, "b-1");
    assert!(result.ok, "{result:?}");
    let argv = other.join("argv");
    until("harness arguments", 30, &|| argv.is_file());
    let args = std::fs::read_to_string(argv).unwrap();
    assert!(!args.lines().any(|arg| arg == "--resume"), "{args}");
    assert!(args.lines().any(|arg| arg == "--session-id"), "{args}");
}

#[test]
fn a_personal_claude_record_must_be_a_regular_file_in_its_project() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    let path = |id| crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), id);
    let parent = path(RECORDED);
    let project = parent.parent().unwrap();
    let folder = dir.join("sessions");
    std::fs::rename(project, &folder).unwrap();
    std::os::unix::fs::symlink(&folder, project).unwrap();
    use_recorded(&eng);
    cleared_unheard(&eng, &work, RECORDED);
    let child = path(REPORTED);
    let other = dir.join("another.jsonl");
    std::fs::rename(&child, &other).unwrap();
    std::os::unix::fs::symlink(&other, &child).unwrap();
    let reply = operator(&eng, Request::SessionList { tree_id: "site".into(), handle: "b-1".into() });
    let Some(ResponseData::Conversations(rows)) = reply.data else { panic!("{reply:?}") };
    let chosen = choose(&eng, "b-1", Some(REPORTED));
    std::fs::remove_file(child).unwrap();
    use_recorded(&eng);

    // The saved conversation is now a link too. A fresh start must
    // remain available even while the agent has a pending handover.
    let handover = queue_handover(&eng, "site", "b-1");
    std::fs::rename(&parent, dir.join("old.jsonl")).unwrap();
    std::os::unix::fs::symlink(&other, &parent).unwrap();
    let started = start(&eng, "b-1");
    let fresh = choose(&eng, "b-1", None);
    assert_eq!(rows.into_iter().map(|row| row.id).collect::<Vec<_>>(), [RECORDED]);
    assert_eq!(chosen.error_code.as_deref(), Some("not_its_conversation"));
    assert_eq!(started.error_code.as_deref(), Some("not_its_conversation"), "{started:?}");
    assert!(started.error.as_deref().is_some_and(|why| why.contains("Claude")), "{started:?}");
    assert!(fresh.ok, "{fresh:?}");
    assert_eq!(waiting_handover(&eng), Some(handover));
}

#[test]
fn harness_fix1_clear_before_first_turn_does_not_resume_superseded_manifest() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    use_recorded(&eng);
    assert!(start(&eng, "b-1").ok);
    hooked(&eng, &harness_caller(&eng), CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"clear","session_id":REPORTED}));
    let cleared = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!(cleared.lineage.conversation_id.as_deref(), Some(REPORTED), "{:?}", cleared.lineage.unsure);
    assert!(cleared.lineage.fresh_unconfirmed);
    stop(&eng, "b-1");
    let argv = work.join("argv");
    let _ = std::fs::remove_file(&argv);
    assert!(start(&eng, "b-1").ok);
    until("new harness arguments", 30, &|| argv.is_file());
    let args = std::fs::read_to_string(argv).unwrap();
    assert!(!args.lines().any(|arg| arg == "--resume"), "{args}");
    assert!(args.lines().any(|arg| arg == "--session-id"), "{args}");
}

#[test]
fn harness_fix1_codex_handover_requires_the_exact_record_id() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    let a = "12345678-0000-7000-8000-000000000001";
    let b = "12345678-0000-7000-8000-000000000002";
    codex_record(&eng, &work, a);
    let expected = codex_record(&eng, &work, b);
    let native = std::fs::read(&expected).unwrap();
    current(&eng, "12345678");
    let (_, preview) = preview_to_claude(&eng);
    assert_eq!(preview.handover.unwrap().readable_id(HandoverChoice::Recorded), None);
    current(&eng, b);
    let (choice, preview) = preview_to_claude(&eng);
    assert_eq!(preview.handover.as_ref().unwrap().readable_id(HandoverChoice::Recorded), Some(b));
    let reply = confirm_claude(&eng, choice, preview, Some(HandoverChoice::Recorded));
    assert!(reply.ok, "{reply:?}");
    let new = eng.db.get_agent("site", "b-1").unwrap();
    let left = new.lineage.left.iter().find(|left| left.id == b).unwrap();
    assert_eq!(left.transcript_path.as_deref(), expected.to_str());
    assert_eq!(std::fs::read(expected).unwrap(), native);
    // This rollout has only a session header. The file the next agent
    // receives must say why there is no dialogue to read.
    let inbox = eng.db.list_inbox("site", "b-1", false).unwrap();
    let message = &inbox.iter().find(|item| item.kind == InboxKind::HarnessHandover).unwrap().body;
    let copy = message.lines().find_map(|line| line.strip_prefix("Plain-text copy: ")).unwrap();
    assert_eq!(std::fs::read_to_string(copy).unwrap().trim(), "Armada found no messages or tool activity to include in this copy.");
}

#[test]
fn harness_fix1_old_turn_end_cannot_mark_replacement_unsure() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, true);
    assert!(start(&eng, "b-1").ok);
    let old = eng.db.get_agent("site", "b-1").unwrap();
    let run = run_of(&eng);
    let reply = change_to_claude(&eng);
    assert!(reply.ok, "{reply:?}");
    assert!(eng.held_at_turn_end(&old, &held_open(&eng, &[RECORDED, REPORTED]), None, run.as_ref().unwrap()).is_none());
    let new = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!(new.manifest.cli, CliKind::Claude);
    assert!(new.lineage.unsure.is_none(), "{:?}", new.lineage.unsure);
}

#[test]
fn harness_fix1_verified_reported_history_path_is_refreshed_without_copy() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, true);
    agy_record(&eng, &dir, &work, REPORTED, true);
    let entry = eng
        .db
        .update_agent("site", "b-1", |agent| {
            agent.lineage.left.push(olo_armada_proto::LeftConversation {
                id: REPORTED.into(),
                via: ConversationChange::Other,
                at_ms: 1,
                cli: Some(CliKind::Antigravity),
                transcript_path: Some(dir.join("obsolete.jsonl").to_string_lossy().into_owned()),
                plain_copy: None,
            });
            agent.lineage.unsure = Some(ConversationUnsure { reported: Some(REPORTED.into()), at_ms: now_ms(), why: "ambiguous report".into(), passed_over: false });
        })
        .unwrap();
    let expected = eng.store_of(&entry.manifest).agy_log(REPORTED);
    let (choice, preview) = preview_to_claude(&eng);
    let changed = confirm_claude(&eng, choice, preview, Some(HandoverChoice::Fresh));
    assert!(changed.ok, "{changed:?}");
    let new = eng.db.get_agent("site", "b-1").unwrap();
    let left = new.lineage.left.iter().find(|left| left.id == REPORTED).unwrap();
    assert_eq!(left.transcript_path.as_deref(), expected.to_str());
    assert!(left.plain_copy.is_none());
}

#[test]
fn harness_fix1_empty_regular_log_is_not_a_handover() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, true);
    let agent = eng.db.get_agent("site", "b-1").unwrap();
    std::fs::write(eng.store_of(&agent.manifest).agy_log(RECORDED), "").unwrap();
    let (choice, preview) = preview_to_claude(&eng);
    assert_eq!(preview.handover.as_ref().unwrap().readable_id(HandoverChoice::Recorded), None);
    assert!(confirm_claude(&eng, choice, preview, None).ok);
    assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.left.iter().all(|left| left.plain_copy.is_none()));
}

#[test]
fn harness_fix2_follow_rechecks_a_start_during_the_probe() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    current(&eng, REPORTED);
    create_read_only_branch(&eng, "fork-one");
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    let parent = eng.db.get_agent("site", "b-1").unwrap();
    let run = run_of(&eng);
    let (arrived, arrival) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let observed = std::thread::scope(|scope| {
        let eng = &*eng;
        let follow = scope.spawn(move || {
            crate::engine::follow::AFTER_FOLLOW_PROBE.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    arrived.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(60)).unwrap();
                }))
            });
            eng.held_at_turn_end(&parent, &held_open(eng, &[REPORTED]), None, run.as_ref().unwrap()).unwrap()
        });
        arrival.recv_timeout(Duration::from_secs(60)).unwrap();
        let result = start(eng, "fork-one");
        release.send(()).unwrap();
        assert!(result.ok, "{result:?}");
        follow.join().unwrap()
    });
    assert_eq!(observed.lineage.conversation_id.as_deref(), Some(RECORDED));
    assert_eq!(observed.lineage.unsure.unwrap().reported.as_deref(), Some(REPORTED));
}

fn listed(eng: &ArmadaEngine) -> Vec<olo_armada_proto::ConversationInfo> {
    let response = operator(eng, Request::SessionList { tree_id: "site".into(), handle: "b-1".into() });
    let Some(ResponseData::Conversations(rows)) = response.data else { panic!("{response:?}") };
    rows
}

fn report_uncertain(eng: &ArmadaEngine, id: &str) {
    eng.db
        .update_agent("site", "b-1", |agent| {
            agent.lineage.unsure = Some(ConversationUnsure { reported: Some(id.into()), at_ms: now_ms(), why: "ambiguous report".into(), passed_over: false });
        })
        .unwrap();
}

#[test]
fn harness_fix2_session_list_uses_exact_codex_ids() {
    let (eng, dir) = test_engine();
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    let prefix = "12345678";
    let full = "12345678-0000-7000-8000-000000000001";
    let expected = codex_record(&eng, &work, full);
    let other = "12345678-0000-7000-8000-000000000002";
    let other_path = codex_record(&eng, &work, other);
    current(&eng, prefix);
    report_uncertain(&eng, full);
    let rows = listed(&eng);
    assert!(!rows.iter().find(|row| row.current).unwrap().there);
    assert_eq!(rows.iter().find(|row| row.reported).unwrap().transcript_path.as_deref(), expected.to_str());
    current(&eng, full);
    report_uncertain(&eng, prefix);
    let rows = listed(&eng);
    assert!(!rows.iter().find(|row| row.reported).unwrap().there);

    let duplicate_dir = expected.parent().unwrap().join("duplicate");
    std::fs::create_dir(&duplicate_dir).unwrap();
    std::fs::copy(&expected, duplicate_dir.join(expected.file_name().unwrap())).unwrap();
    report_uncertain(&eng, other);
    let rows = listed(&eng);
    assert!(!rows.iter().find(|row| row.current).unwrap().there);
    assert_eq!(rows.iter().find(|row| row.reported).unwrap().transcript_path.as_deref(), other_path.to_str());
}

#[test]
fn session_list_does_not_read_another_codex_sessions_words_from_a_historical_path() {
    let (eng, dir) = test_engine();
    let (work, sessions) = codex_agent(&eng, &dir);
    let path = rollout(&sessions, 22, RECORDED, serde_json::json!({"id":RECORDED, "cwd":work}));
    eng.db
        .update_agent("site", "b-1", |agent| {
            agent.lineage.left.push(olo_armada_proto::LeftConversation {
                id: RECORDED.into(),
                via: ConversationChange::Other,
                at_ms: 1,
                cli: Some(CliKind::Codex),
                transcript_path: path.to_str().map(str::to_owned),
                plain_copy: None,
            });
        })
        .unwrap();
    let previous = || listed(&eng).into_iter().find(|row| row.id == RECORDED).unwrap();
    assert!(previous().there);
    let foreign = rollout(&sessions, 22, RECORDED, serde_json::json!({"id":REPORTED, "cwd":work}));
    tell(&foreign, &[serde_json::json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text","text":"Another project"}]}})]);
    let row = previous();
    assert!(!row.there && row.first_words.is_none() && row.transcript_path.is_none(), "{row:?}");
}

#[test]
fn harness_fix2_session_list_keeps_foreign_history_separate() {
    let (eng, dir) = test_engine();
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    eng.db
        .update_agent("site", "b-1", |agent| {
            agent.manifest.cli = CliKind::Codex;
            agent.lineage.left.push(olo_armada_proto::LeftConversation {
                id: REPORTED.into(),
                via: ConversationChange::Other,
                at_ms: 1,
                cli: Some(CliKind::Claude),
                transcript_path: None,
                plain_copy: None,
            });
        })
        .unwrap();
    current(&eng, RECORDED);
    let expected = codex_record(&eng, &work, REPORTED);
    report_uncertain(&eng, REPORTED);
    let rows = listed(&eng);
    let row = rows.iter().find(|row| row.reported).unwrap();
    assert_eq!(row.cli, Some(CliKind::Codex));
    assert_eq!(row.transcript_path.as_deref(), expected.to_str());
    assert!(rows.iter().any(|row| row.id == REPORTED && row.cli == Some(CliKind::Claude) && !row.reported));

    // A bare ID from oa or an older app cannot identify either row.
    let bare = choose(&eng, "b-1", Some(REPORTED));
    assert_eq!(bare.error_code.as_deref(), Some("foreign_conversation"));
    assert!(listed(&eng).iter().any(|row| row.id == RECORDED && row.current));
    let picked = operator(&eng, Request::SessionUse { tree_id: "site".into(), handle: "b-1".into(), conversation_id: Some(REPORTED.into()), conversation_cli: row.cli });
    assert!(picked.ok, "{picked:?}");
    let now = listed(&eng);
    assert!(now.iter().any(|row| row.id == REPORTED && row.cli == Some(CliKind::Codex) && row.current));
    assert!(now.iter().any(|row| row.id == REPORTED && row.cli == Some(CliKind::Claude) && !row.current));
}

#[test]
fn harness_fix3_handover_rejects_log_truncated_before_copy() {
    for keep_first in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = prepare_agy(&eng, &dir);
        agy_record(&eng, &dir, &work, RECORDED, true);
        let old = eng.db.get_agent("site", "b-1").unwrap();
        let path = eng.store_of(&old.manifest).agy_log(RECORDED);
        let first = std::fs::read(&path).unwrap();
        let mut two = first.clone();
        two.extend_from_slice(&first);
        std::fs::write(&path, two).unwrap();
        crate::engine::handover_copy::BEFORE_COPY_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::fs::write(path, if keep_first { first } else { Vec::new() }).unwrap();
            }))
        });
        let changed = change_to_claude(&eng);
        assert_eq!(changed.error_code.as_deref(), Some("harness_change_stopped"), "{changed:?}");
        assert_eq!(eng.db.get_agent("site", "b-1").unwrap().manifest.cli, CliKind::Antigravity);
    }
}

#[test]
fn harness_fix2_pending_verification_is_retired_on_harness_change() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, true);
    assert!(start(&eng, "b-1").ok);
    let key = ("site".to_owned(), "b-1".to_owned());
    assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key));
    let reply = change_to_claude(&eng);
    assert!(reply.ok, "{reply:?}");
    assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key));
}

#[test]
fn harness_fix2_branch_timer_cannot_mark_the_replacement_unsure() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Pi, dir.join("fake-claude"));
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    let key = ("site".to_owned(), "b-1".to_owned());
    let at = Instant::now();
    hold_branch(&eng, at);
    let (arrived, arrival) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let eng = &*eng;
        let timer = scope.spawn(move || {
            crate::engine::follow::AFTER_BRANCH_TAKEN.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    arrived.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(60)).unwrap();
                }))
            });
            eng.branch_settled(&key, Some(at), None).unwrap();
        });
        arrival.recv_timeout(Duration::from_secs(60)).unwrap();
        let choice = HarnessChoice { cli: CliKind::Pi, model: None, effort: HarnessEffort::Default };
        let preview = operator(eng, Request::AgentHarnessPreview { tree_id: "site".into(), handle: "b-1".into(), choice: choice.clone() });
        let Some(ResponseData::HarnessPreview(confirmed)) = preview.data else { panic!("{preview:?}") };
        let reply = operator(eng, Request::harness_change("site".into(), "b-1".into(), choice, confirmed, false, None));
        release.send(()).unwrap();
        assert!(reply.ok, "{reply:?}");
        timer.join().unwrap();
    });
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!(now.manifest.cli, CliKind::Pi);
    assert!(now.lineage.unsure.is_none(), "{:?}", now.lineage.unsure);
}

fn save_held_resume(eng: &ArmadaEngine, agent: &StoredAgent, held: &[crate::conversations::HeldConversation], run: &follow::ReportRun) -> Option<StoredAgent> {
    let mut read = LookRead::for_pty(agent, &run.pty_id);
    let now = eng.held_at_turn_end(agent, held, Some((RECORDED, &mut read)), run);
    read.resume.as_ref()?;
    eng.save_look(now.unwrap_or_else(|| agent.clone()), &mut read)
}

#[test]
fn harness_fix2_retired_pty_cannot_follow_same_conversation() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    let retired = run_of(&eng).unwrap();
    stop(&eng, "b-1");
    assert!(start(&eng, "b-1").ok);
    let now = eng.db.get_agent("site", "b-1").unwrap();
    let active = run_of(&eng).unwrap();
    assert_ne!(retired.pty_id, active.pty_id);
    assert_eq!(now.lineage.conversation_id.as_deref(), Some(RECORDED));
    assert!(save_held_resume(&eng, &now, &held_open(&eng, &[RECORDED]), &retired).is_none());
    assert!(save_held_resume(&eng, &now, &held_open(&eng, &[RECORDED]), &active).unwrap().lineage.resume_verified);
}

#[test]
fn harness_fix2_codex_confirmation_walks_records_once_per_phase() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    codex_record(&eng, &work, RECORDED);
    codex_record(&eng, &work, REPORTED);
    current(&eng, RECORDED);
    report_uncertain(&eng, REPORTED);
    let (choice, preview) = preview_to_claude(&eng);
    crate::conversations::CODEX_RECORD_WALKS.with(|count| count.set(0));
    let reply = confirm_claude(&eng, choice, preview, Some(HandoverChoice::Reported));
    assert!(reply.ok, "{reply:?}");
    assert_eq!(crate::conversations::CODEX_RECORD_WALKS.with(|count| count.get()), 2);
}

#[test]
fn harness_fix2_stale_look_does_not_classify_the_replacement() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = prepare_agy(&eng, &dir);
    agy_record(&eng, &dir, &work, RECORDED, true);
    std::fs::write(work.join("old-screen"), bash_box("old-only-command")).unwrap();
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&dir, "old-agy", "cat old-screen; exec sleep 3600"));
    assert!(start(&eng, "b-1").ok);
    until("old terminal drew its approval", 30, &|| eng.ptys.get("site", "b-1").is_some_and(|session| session.plain_text(80).contains("old-only-command")));
    eng.look_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.look_hold);
    assert!(eng.look_hold.reached(30));
    let before = events_of(&eng, EventKind::ApprovalNeeded).len();
    let reply = change_to_claude(&eng);
    assert!(reply.ok, "{reply:?}");
    let tick = eng.monitor_heartbeat_ms.load(Ordering::Relaxed);
    drop(held);
    until("the interrupted watch completed", 30, &|| eng.monitor_heartbeat_ms.load(Ordering::Relaxed) > tick);
    assert_eq!(events_of(&eng, EventKind::ApprovalNeeded).len(), before);
}

#[test]
fn harness_fix3_branch_settles_after_stop_without_replacement() {
    for choose_after_stop in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let key = ("site".to_owned(), "b-1".to_owned());
        let at = Instant::now();
        hold_branch(&eng, at);
        let (arrived, arrival) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let eng = &*eng;
            let timer = scope.spawn(move || {
                crate::engine::follow::AFTER_BRANCH_TAKEN.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        arrived.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(60)).unwrap();
                    }));
                });
                eng.branch_settled(&key, Some(at), None).unwrap();
            });
            arrival.recv_timeout(Duration::from_secs(60)).unwrap();
            stop(eng, "b-1");
            let at_stop = eng.db.get_agent("site", "b-1").unwrap().lineage.unsure;
            let chosen = choose_after_stop
                .then(|| operator(eng, Request::SessionUse { tree_id: "site".into(), handle: "b-1".into(), conversation_id: Some(RECORDED.into()), conversation_cli: Some(CliKind::Claude) }));
            release.send(()).unwrap();
            timer.join().unwrap();
            assert_eq!(at_stop.and_then(|unsure| unsure.reported).as_deref(), Some(REPORTED));
            if let Some(chosen) = chosen {
                assert!(chosen.ok, "{chosen:?}");
            }
        });
        let stopped = eng.db.get_agent("site", "b-1").unwrap();
        assert!(eng.ptys.get("site", "b-1").is_none());
        assert_eq!(stopped.lineage.unsure.and_then(|unsure| unsure.reported).as_deref(), if choose_after_stop { None } else { Some(REPORTED) });
    }
}

#[test]
fn harness_fix3_retired_codex_hook_cannot_set_replacement_lineage() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, r#"if [ "$1" = --help ]; then exit 0; fi; printf 'Ready\n'; exec sleep 3600"#, Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
    eng.agy_auth.override_cli(CliKind::Antigravity, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    assert!(start(&eng, "b-1").ok);
    eng.db.update_agent("site", "b-1", |agent| agent.lineage.started_with.as_mut().unwrap().codex_hooks = true).unwrap();
    assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.is_none());
    let path = codex_record(&eng, &work, REPORTED);
    let caller = agent_caller(&eng, "site", "b-1");
    let report = serde_json::json!({"hook_event_name":"SessionStart", "session_id":REPORTED, "transcript_path":path});
    let (arrived, arrival) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let before = std::thread::scope(|scope| {
        let eng = &*eng;
        let hook = scope.spawn(move || {
            crate::engine::hooks::AFTER_CODEX_ROLLOUT_LOOKUP.with(|held| {
                *held.borrow_mut() = Some(Box::new(move || {
                    arrived.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(60)).unwrap();
                }))
            });
            eng.handle(RpcEnvelope { id: 9, caller, request: Request::AgentHook { harness: CliKind::Codex, report } })
        });
        arrival.recv_timeout(Duration::from_secs(60)).unwrap();
        let choice = HarnessChoice { cli: CliKind::Antigravity, model: None, effort: HarnessEffort::Default };
        let preview = operator(eng, Request::AgentHarnessPreview { tree_id: "site".into(), handle: "b-1".into(), choice: choice.clone() });
        let Some(ResponseData::HarnessPreview(confirmed)) = preview.data else { panic!("{preview:?}") };
        let reply = operator(eng, Request::harness_change("site".into(), "b-1".into(), choice, confirmed, false, None));
        let before = eng.db.get_agent("site", "b-1").unwrap().lineage;
        release.send(()).unwrap();
        assert!(reply.ok, "{reply:?}");
        assert!(hook.join().unwrap().ok);
        before
    });
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!(now.manifest.cli, CliKind::Antigravity);
    assert_eq!(now.lineage.conversation_id, before.conversation_id);
    assert_eq!(now.lineage.cli_session_id, before.cli_session_id);
    assert_eq!(now.lineage.transcript_path, before.transcript_path);
}

#[test]
fn harness_fix3_retired_look_does_not_reraise_a_standing_box() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Antigravity, write_fake_script(&dir, "fresh-agy", "printf 'Ready\n'; exec sleep 3600"));
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    show(&work, 0, &bash_box("old-only-command"));
    until("the outgoing approval is raised", 30, &|| !events_of(&eng, EventKind::ApprovalNeeded).is_empty());
    eng.reraise_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.reraise_hold);
    eng.force_reraise.store(true, Ordering::Relaxed);
    assert!(eng.reraise_hold.reached(30));
    let before = events_of(&eng, EventKind::ApprovalReraised).len();
    let choice = HarnessChoice { cli: CliKind::Antigravity, model: None, effort: HarnessEffort::Default };
    let preview = operator(&eng, Request::AgentHarnessPreview { tree_id: "site".into(), handle: "b-1".into(), choice: choice.clone() });
    let Some(ResponseData::HarnessPreview(confirmed)) = preview.data else { panic!("{preview:?}") };
    let reply = operator(&eng, Request::harness_change("site".into(), "b-1".into(), choice, confirmed, false, None));
    assert!(reply.ok, "{reply:?}");
    let tick = eng.monitor_heartbeat_ms.load(Ordering::Relaxed);
    drop(held);
    until("the interrupted look completed", 30, &|| eng.monitor_heartbeat_ms.load(Ordering::Relaxed) > tick);
    assert_eq!(events_of(&eng, EventKind::ApprovalReraised).len(), before);
}

#[test]
fn harness_fix3_retired_look_cannot_consume_a_resumed_replacements_first_turn() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Pi, dir.join("fake-claude"));
    let records = dir.join("pi-records");
    std::fs::create_dir(&records).unwrap();
    eng.db
        .update_agent("site", "b-1", |agent| {
            agent.manifest.cli = CliKind::Pi;
            agent.manifest.env.insert("PI_CODING_AGENT_SESSION_DIR".into(), records.to_string_lossy().into_owned());
        })
        .unwrap();
    for id in [RECORDED, REPORTED] {
        std::fs::write(records.join(format!("2026-12-23_{id}.jsonl")), format!("{}\n", serde_json::json!({"type":"session","id":id,"cwd":work}))).unwrap();
    }
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    let key = ("site".to_owned(), "b-1".to_owned());
    let pending = || eng.pending_stage2_verify.lock().unwrap().contains_key(&key);
    assert!(pending());
    show(&work, 0, "\x1b[999;1HWorking…");
    until("the outgoing turn is working", 30, &|| matches!(eng.db.get_agent("site", "b-1").unwrap().state, AgentState::Working));
    eng.stage2_hold.hold(key.clone());
    let held = Release(&eng.stage2_hold);
    show(&work, 1, "\x1b[999;1H> ");
    assert!(eng.stage2_hold.reached(30), "state {:?}, screen {:?}", eng.db.get_agent("site", "b-1").unwrap().state, eng.ptys.get("site", "b-1").unwrap().active_screen_text());
    stop(&eng, "b-1");
    assert!(!pending());
    std::fs::remove_file(work.join("show0")).unwrap();
    std::fs::remove_file(work.join("show1")).unwrap();
    current(&eng, REPORTED);
    show(&work, 0, "\x1b[999;1HWorking…");
    assert!(start(&eng, "b-1").ok);
    assert!(pending());
    drop(held);
    until("the replacement is working", 30, &|| matches!(eng.db.get_agent("site", "b-1").unwrap().state, AgentState::Working));
    show(&work, 1, "\x1b[999;1H> ");
    until("the replacement's first turn was verified", 30, &|| matches!(eng.db.get_agent("site", "b-1").unwrap().state, AgentState::ResumeMismatch { .. }));
    let now = eng.db.get_agent("site", "b-1").unwrap();
    let AgentState::ResumeMismatch { expected, actual } = now.state else { unreachable!() };
    assert!(expected.starts_with(REPORTED), "{expected}");
    assert!(actual.contains("not written by its first turn"), "{actual}");
    assert!(!pending());
}

#[test]
fn harness_fix4_paired_claude_fork_cannot_overwrite_an_explicit_choice() {
    let mut outcomes = Vec::new();
    for (fork_first, choose_after_stop) in [(false, true), (true, true), (false, false), (true, false)] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec /bin/bash -c 'exec -a claude /bin/sleep 3600'", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_branch_record(&eng, &work);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        eng.hold_clock();
        let start_report = serde_json::json!({"hook_event_name":"SessionStart","source":"fork","session_id":REPORTED});
        let end_report = serde_json::json!({"hook_event_name":"SessionEnd","session_id":RECORDED});
        let (first, second) = if fork_first { (start_report, end_report) } else { (end_report, start_report) };
        hooked(&eng, &caller, CliKind::Claude, first);
        let (arrived, arrival) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let eng = &*eng;
            let pair = scope.spawn(move || {
                crate::engine::follow::BEFORE_FOLLOW_COMMIT.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        arrived.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(60)).unwrap();
                    }))
                });
                hooked(eng, &caller, CliKind::Claude, second);
            });
            arrival.recv_timeout(Duration::from_secs(30)).unwrap();
            stop(eng, "b-1");
            let choice = choose_after_stop
                .then(|| operator(eng, Request::SessionUse { tree_id: "site".into(), handle: "b-1".into(), conversation_id: Some(RECORDED.into()), conversation_cli: Some(CliKind::Claude) }));
            release.send(()).unwrap();
            pair.join().unwrap();
            if let Some(choice) = choice {
                assert!(choice.ok, "{choice:?}");
            }
        });
        let now = eng.db.get_agent("site", "b-1").unwrap();
        outcomes.push((now.lineage.conversation_id, now.manifest.conversation_id));
        assert!(!events_of(&eng, EventKind::DaemonNotice).iter().any(|event| event.payload["conversation_to_choose"] == true), "a branch being followed was asked about");
    }
    let expected = (Some(RECORDED.to_owned()), Some(RECORDED.to_owned()));
    let followed = (Some(REPORTED.to_owned()), None);
    assert_eq!(outcomes, vec![expected.clone(), expected, followed.clone(), followed], "both orders with and without an explicit choice");
}

#[test]
fn harness_fix4_handover_rejects_replaced_codex_record_before_stamping() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    let path = codex_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    let (choice, preview) = preview_to_claude(&eng);
    assert!(preview.handover.as_ref().unwrap().recorded.as_ref().unwrap().readable);
    crate::engine::change_harness::AFTER_HANDOVER_PATHS.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let replacement = path.with_extension("replacement");
            std::fs::write(
                &replacement,
                format!(
                    "{}\n{}\n",
                    serde_json::json!({"type":"session_meta","payload":{"id":REPORTED,"cwd":work}}),
                    serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Another conversation"}]}})
                ),
            )
            .unwrap();
            std::fs::rename(replacement, path).unwrap();
        }))
    });
    let changed = confirm_claude(&eng, choice, preview, Some(HandoverChoice::Recorded));
    assert_eq!(changed.error_code.as_deref(), Some("harness_change_stopped"), "{changed:?}");
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().manifest.cli, CliKind::Codex);
}

#[test]
fn harness_fix4_first_codex_hook_cannot_claim_a_reserved_or_live_conversation() {
    let mut outcomes = Vec::new();
    for reserve_only in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "if [ \"$1\" = --help ]; then exit 0; fi; printf 'Ready\\n'; exec sleep 3600", Default::default(), vec![]);
        eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
        eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
        assert!(start(&eng, "b-1").ok);
        eng.db.update_agent("site", "b-1", |agent| agent.lineage.started_with.as_mut().unwrap().codex_hooks = true).unwrap();
        assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.is_none());
        let path = codex_record(&eng, &work, REPORTED);
        let mut other = AgentManifest::minimal("site", "fork-one", CliKind::Codex, work.to_string_lossy());
        other.policy.allow_token_pool = false;
        assert!(operator(&eng, Request::AgentUpsert { manifest: other, start_now: false }).ok);
        let caller = agent_caller(&eng, "site", "b-1");
        let report = serde_json::json!({"hook_event_name":"SessionStart", "session_id":REPORTED, "transcript_path":path});
        let (arrived, arrival) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let eng = &*eng;
            let hook = scope.spawn(move || {
                crate::engine::hooks::AFTER_CODEX_ROLLOUT_LOOKUP.with(|held| {
                    *held.borrow_mut() = Some(Box::new(move || {
                        arrived.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(60)).unwrap();
                    }))
                });
                eng.handle(RpcEnvelope { id: 9, caller, request: Request::AgentHook { harness: CliKind::Codex, report } })
            });
            arrival.recv_timeout(Duration::from_secs(60)).unwrap();
            let chosen = operator(eng, Request::SessionUse { tree_id: "site".into(), handle: "fork-one".into(), conversation_id: Some(REPORTED.into()), conversation_cli: Some(CliKind::Codex) });
            assert!(chosen.ok, "{chosen:?}");
            if reserve_only {
                let (admitted, ready) = std::sync::mpsc::channel();
                let (publish, paused) = std::sync::mpsc::channel();
                let other = scope.spawn(move || {
                    BEFORE_RESUME_PUBLICATION.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(move || {
                            admitted.send(()).unwrap();
                            paused.recv_timeout(Duration::from_secs(60)).unwrap();
                        }))
                    });
                    start(eng, "fork-one")
                });
                ready.recv_timeout(Duration::from_secs(60)).unwrap();
                assert!(eng.ptys.get("site", "fork-one").is_none());
                release.send(()).unwrap();
                let hooked = hook.join().unwrap();
                publish.send(()).unwrap();
                let started = other.join().unwrap();
                assert!(hooked.ok);
                assert!(started.ok, "{started:?}");
            } else {
                let started = start(eng, "fork-one");
                release.send(()).unwrap();
                assert!(started.ok, "{started:?}");
                assert!(hook.join().unwrap().ok);
            }
        });
        let now = eng.db.get_agent("site", "b-1").unwrap();
        outcomes.push(now.lineage.conversation_id);
        assert_eq!(eng.db.get_agent("site", "fork-one").unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
    }
    assert_eq!(outcomes, vec![None, None], "live and reserved");
}

#[test]
fn harness_fix4_answered_approval_is_not_reraised_by_the_same_pty() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    show(&work, 0, &bash_box("old-only-command"));
    until("the approval is raised", 30, &|| matches!(eng.db.get_agent("site", "b-1").unwrap().state, AgentState::WaitingApproval(_)));
    eng.reraise_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.reraise_hold);
    eng.force_reraise.store(true, Ordering::Relaxed);
    assert!(eng.reraise_hold.reached(30));
    let before = events_of(&eng, EventKind::ApprovalReraised).len();
    let AgentState::WaitingApproval(box_) = eng.db.get_agent("site", "b-1").unwrap().state else { panic!("no approval") };
    let answer = operator(&eng, Request::Approve { tree_id: "site".into(), handle: "b-1".into(), approval_id: box_.approval_id, choice_index: 1, allow_mode_change: false, reason: None });
    assert!(answer.ok, "{answer:?}");
    show(&work, 1, CLAUDE_IDLE);
    eng.force_reraise.store(false, Ordering::Relaxed);
    let tick = eng.monitor_heartbeat_ms.load(Ordering::Relaxed);
    drop(held);
    until("the interrupted look completed", 30, &|| eng.monitor_heartbeat_ms.load(Ordering::Relaxed) > tick);
    assert_eq!(events_of(&eng, EventKind::ApprovalReraised).len(), before);
}

#[test]
fn harness_fix4_only_a_live_standing_approval_can_be_reraised() {
    for exited in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        show(&work, 0, &bash_box("standing-command"));
        until("the approval is raised", 30, &|| matches!(eng.db.get_agent("site", "b-1").unwrap().state, AgentState::WaitingApproval(_)));
        let key = ("site".into(), "b-1".into());
        eng.reraise_hold.hold(key);
        let held = Release(&eng.reraise_hold);
        eng.force_reraise.store(true, Ordering::Relaxed);
        assert!(eng.reraise_hold.reached(30));
        let before = events_of(&eng, EventKind::ApprovalReraised).len();
        if exited {
            let session = eng.ptys.get("site", "b-1").unwrap();
            session.terminate(Duration::ZERO);
            until("the terminal's program has exited", 30, &|| !session.is_alive());
            assert!(eng.ptys.get("site", "b-1").is_some_and(|current| current.pty_id == session.pty_id));
        }
        eng.force_reraise.store(false, Ordering::Relaxed);
        let tick = eng.monitor_heartbeat_ms.load(Ordering::Relaxed);
        drop(held);
        until("the interrupted look completed", 30, &|| eng.monitor_heartbeat_ms.load(Ordering::Relaxed) > tick);
        assert_eq!(events_of(&eng, EventKind::ApprovalReraised).len(), before + usize::from(!exited));
    }
}

#[test]
fn harness_fix4_retired_timer_does_not_announce_an_unsure_choice_already_resolved() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    let key = ("site".to_owned(), "b-1".to_owned());
    let at = Instant::now();
    hold_branch(&eng, at);
    let pushes = eng.subscribe_push();
    let (arrived, arrival) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let before = std::thread::scope(|scope| {
        let eng = &*eng;
        let timer = scope.spawn(move || {
            crate::engine::follow::AFTER_UNSURE_MARKED.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    arrived.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(60)).unwrap();
                }))
            });
            eng.branch_settled(&key, Some(at), None).unwrap();
        });
        arrival.recv_timeout(Duration::from_secs(30)).unwrap();
        stop(eng, "b-1");
        let choice = operator(eng, Request::SessionUse { tree_id: "site".into(), handle: "b-1".into(), conversation_id: Some(RECORDED.into()), conversation_cli: Some(CliKind::Claude) });
        let before = eng.db.list_events_since("site", 0, &[EventKind::DaemonNotice], 1000).unwrap().len();
        while pushes.try_recv().is_ok() {}
        release.send(()).unwrap();
        timer.join().unwrap();
        assert!(choice.ok, "{choice:?}");
        before
    });
    assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.unsure.is_none());
    assert_eq!(events_of(&eng, EventKind::DaemonNotice).len(), before);
    assert!(!pushes.try_iter().any(|push| matches!(push, ServerPush::AgentUpdated(agent) if agent.handle == "b-1" && agent.lineage.unsure.is_some())));
}

#[test]
fn harness_fix4_an_unsure_conversation_is_announced_while_its_marking_stands() {
    let mut announced = Vec::new();
    for stopped in [true, false] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = prepare_agy(&eng, &dir);
        agy_record(&eng, &dir, &work, RECORDED, true);
        assert!(start(&eng, "b-1").ok);
        let agent = eng.db.get_agent("site", "b-1").unwrap();
        let run = run_of(&eng);
        let (arrived, arrival) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (eng, ended) = (&*eng, agent.clone());
            let turn_end = scope.spawn(move || {
                crate::engine::follow::AFTER_UNSURE_MARKED.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        arrived.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(60)).unwrap();
                    }))
                });
                eng.held_at_turn_end(&ended, &held_open(eng, &[RECORDED, REPORTED]), None, run.as_ref().unwrap());
            });
            arrival.recv_timeout(Duration::from_secs(60)).unwrap();
            if stopped {
                stop(eng, "b-1");
            } else {
                eng.passed_over(&agent, "its conversation is unsure", "restarted");
            }
            release.send(()).unwrap();
            turn_end.join().unwrap();
        });
        // Activity asks the person to choose from the notice that carries this marking's time.
        let marked = eng.db.get_agent("site", "b-1").unwrap().lineage.unsure.unwrap().at_ms;
        announced.push(events_of(&eng, EventKind::DaemonNotice).iter().filter(|event| event.payload["conversation_to_choose"] == true && event.payload["at_ms"] == marked).count());
    }
    assert_eq!(announced, vec![1, 1], "after Stop, and after a restart passed over the agent");
}

#[test]
fn harness_fix5_first_codex_hook_checks_every_other_owner() {
    let mut outcomes = Vec::new();
    // Stopped: b-1 left the conversation and fork-one, stopped, chose it since.
    // Starting: only fork-one's entry names it while its start is admitted.
    // Reported: only the unsure report of fork-one's live run names it.
    // Running: only fork-one's entry names it while it runs, its start long admitted.
    for how in ["stopped", "starting", "reported", "running"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "if [ \"$1\" = --help ]; then exit 0; fi; printf 'Ready\\n'; exec sleep 3600", Default::default(), vec![]);
        eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
        eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
        codex_record(&eng, &work, RECORDED);
        let path = codex_record(&eng, &work, REPORTED);
        neighbour(&eng, CliKind::Codex, &work);
        if how == "stopped" {
            for id in [Some(REPORTED), None] {
                let chosen = choose(&eng, "b-1", id);
                assert!(chosen.ok, "{chosen:?}");
            }
        }
        assert!(start(&eng, "b-1").ok);
        eng.db.update_agent("site", "b-1", |agent| agent.lineage.started_with.as_mut().unwrap().codex_hooks = true).unwrap();
        assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.is_none());
        let caller = agent_caller(&eng, "site", "b-1");
        let report = serde_json::json!({"hook_event_name":"SessionStart", "session_id":REPORTED, "transcript_path":path});
        match how {
            "stopped" => {
                let chosen = choose(&eng, "fork-one", Some(REPORTED));
                assert!(chosen.ok, "{chosen:?}");
                hooked(&eng, &caller, CliKind::Codex, report);
            }
            "starting" => {
                named_by_entry_alone(&eng, REPORTED);
                let (held, admitted, publish) = pause();
                std::thread::scope(|scope| {
                    let eng = &*eng;
                    let other = scope.spawn(move || {
                        BEFORE_RESUME_PUBLICATION.with(|hook| *hook.borrow_mut() = Some(held));
                        start(eng, "fork-one")
                    });
                    admitted.recv_timeout(REACHED_WITHIN).unwrap();
                    hooked(eng, &caller, CliKind::Codex, report);
                    publish.send(()).unwrap();
                    let started = other.join().unwrap();
                    assert!(started.ok, "{started:?}");
                });
            }
            "running" => {
                assert!(start(&eng, "fork-one").ok);
                named_by_entry_alone(&eng, REPORTED);
                assert!(eng.ptys.get("site", "fork-one").unwrap().is_alive());
                assert!(!eng.lock_conversation_starts().contains_key(&(CliKind::Codex, REPORTED.to_owned())), "no start holds it");
                hooked(&eng, &caller, CliKind::Codex, report);
            }
            _ => {
                let chosen = choose(&eng, "fork-one", Some(RECORDED));
                assert!(chosen.ok, "{chosen:?}");
                assert!(start(&eng, "fork-one").ok);
                eng.db
                    .update_agent("site", "fork-one", |agent| {
                        agent.lineage.unsure = Some(ConversationUnsure { reported: Some(REPORTED.into()), at_ms: now_ms(), why: "ambiguous report".into(), passed_over: false });
                    })
                    .unwrap();
                hooked(&eng, &caller, CliKind::Codex, report);
            }
        }
        outcomes.push((how, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id));
    }
    assert_eq!(outcomes, [("stopped", None), ("starting", None), ("reported", None), ("running", None)]);
}

#[test]
fn harness_fix5_a_restart_and_its_last_runs_report_agree() {
    let mut outcomes = Vec::new();
    // The last run was stopped, or it ended by itself and its terminal is still registered.
    // Its report is a hook's, or the watch's of what it held at a turn's end.
    for (stopped, watched) in [(true, false), (false, false), (false, true)] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_branch_record(&eng, &work);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        eng.hold_clock();
        let (agent, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng));
        if !watched {
            hooked(&eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionEnd","session_id":RECORDED}));
        }
        let (following, paired, follow) = pause();
        let (admitted, reserved, publish) = pause();
        let untold = eng.hold_end_tells();
        std::thread::scope(|scope| {
            let eng = &*eng;
            let old = scope.spawn(move || {
                crate::engine::follow::BEFORE_FOLLOW_COMMIT.with(|hook| *hook.borrow_mut() = Some(following));
                if watched {
                    eng.held_at_turn_end(&agent, &held_open(eng, &[REPORTED]), None, run.as_ref().unwrap());
                } else {
                    hooked(eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"fork","session_id":REPORTED}));
                }
            });
            paired.recv_timeout(REACHED_WITHIN).unwrap();
            if stopped {
                stop(eng, "b-1");
            } else {
                ends_by_itself(eng);
            }
            let _ = std::fs::remove_file(work.join("argv"));
            let new = scope.spawn(move || {
                BEFORE_RESUME_PUBLICATION.with(|hook| *hook.borrow_mut() = Some(admitted));
                start(eng, "b-1")
            });
            reserved.recv_timeout(REACHED_WITHIN).unwrap();
            follow.send(()).unwrap();
            old.join().unwrap();
            publish.send(()).unwrap();
            let started = new.join().unwrap();
            assert!(started.ok, "{started:?}");
        });
        drop(untold);
        let argv = work.join("argv");
        until("the replacement's arguments", 30, &|| argv.is_file());
        let args = std::fs::read_to_string(argv).unwrap();
        let resumed = args.lines().skip_while(|arg| *arg != "--resume").nth(1).map(str::to_owned);
        let told = events_of(&eng, EventKind::DaemonNotice).iter().any(|event| event.payload["conversation_changed"] == true && event.payload["to"] == REPORTED);
        outcomes.push(((stopped, watched), resumed, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id, told));
    }
    // The replacement resumes what its record names, and that is what was told: the branch
    // whose two halves were heard, and nothing of what the ended run held.
    let (recorded, reported) = (|| Some(RECORDED.to_owned()), || Some(REPORTED.to_owned()));
    assert_eq!(outcomes, [((true, false), reported(), reported(), true), ((false, false), reported(), reported(), true), ((false, true), recorded(), recorded(), false)]);
}

#[test]
fn harness_fix5_a_start_asks_about_a_fork_its_last_run_left_unsettled() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_branch_record(&eng, &work);
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    // The run ends by itself, and a person starts the agent before the watch tells its end.
    let untold = eng.hold_end_tells();
    hold_branch(&eng, Instant::now());
    ends_by_itself(&eng);
    let started = start(&eng, "b-1");
    drop(untold);
    assert_eq!(started.error_code.as_deref(), Some("conversation_to_choose"), "{started:?}");
    let unsure = eng.db.get_agent("site", "b-1").unwrap().lineage.unsure;
    assert_eq!(unsure.and_then(|unsure| unsure.reported).as_deref(), Some(REPORTED));
}

#[test]
fn harness_fix5_a_report_belongs_to_the_run_it_came_from() {
    let mut outcomes = Vec::new();
    // The replacement has saved its start and said SessionEnd, or its start isn't saved yet.
    for (source, saved) in [("fork", true), ("clear", false)] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_branch_record(&eng, &work);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        let (probed, arrival, release) = pause();
        std::thread::scope(|scope| {
            let old = {
                let eng = &*eng;
                scope.spawn(move || {
                    crate::engine::follow::AFTER_REPORT_PROBE.with(|hook| *hook.borrow_mut() = Some(probed));
                    hooked(eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":source,"session_id":REPORTED}));
                })
            };
            arrival.recv_timeout(REACHED_WITHIN).unwrap();
            stop(&eng, "b-1");
            if saved {
                assert!(start(&eng, "b-1").ok);
                hooked(&eng, &harness_caller(&eng), CliKind::Claude, serde_json::json!({"hook_event_name":"SessionEnd","session_id":RECORDED}));
                release.send(()).unwrap();
                old.join().unwrap();
            } else {
                eng.start_hold.hold(("site".into(), "b-1".into()));
                let held = Release(&eng.start_hold);
                let new = {
                    let eng = &*eng;
                    scope.spawn(move || start(eng, "b-1"))
                };
                assert!(eng.start_hold.reached(60));
                release.send(()).unwrap();
                old.join().unwrap();
                drop(held);
                let started = new.join().unwrap();
                assert!(started.ok, "{started:?}");
            }
        });
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((source, now.conversation_id, now.unsure.and_then(|unsure| unsure.reported)));
    }
    assert_eq!(outcomes, [("fork", Some(RECORDED.to_owned()), None), ("clear", Some(RECORDED.to_owned()), None)]);
}

fn import(eng: &ArmadaEngine, handle: &str, work: &Path) -> RpcReply {
    operator(
        eng,
        Request::SessionImport {
            tree_id: "site".into(),
            handle: handle.into(),
            cli: CliKind::Claude,
            source_home: eng.home_dir.to_string_lossy().into_owned(),
            conversation_id: REPORTED.into(),
            source_cwd: work.to_string_lossy().into_owned(),
            target_cwd: None,
        },
    )
}

#[test]
fn harness_fix5_an_import_cannot_take_another_agents_conversation() {
    let mut outcomes = Vec::new();
    for (how, target) in [("recorded", "b-1"), ("recorded", "new-one"), ("starting", "b-1"), ("chosen while importing", "b-1")] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_record(&eng, &work, REPORTED);
        current(&eng, RECORDED);
        let marking = ConversationUnsure { reported: Some("another-conversation".into()), at_ms: now_ms(), why: "ambiguous report".into(), passed_over: false };
        eng.db.update_agent("site", "b-1", |agent| agent.lineage.unsure = Some(marking.clone())).unwrap();
        neighbour(&eng, CliKind::Claude, &work);
        let imported = match how {
            "recorded" => {
                let chosen = choose(&eng, "fork-one", Some(REPORTED));
                assert!(chosen.ok, "{chosen:?}");
                import(&eng, target, &work)
            }
            "starting" => {
                named_by_entry_alone(&eng, REPORTED);
                let (held, admitted, publish) = pause();
                std::thread::scope(|scope| {
                    let eng = &*eng;
                    let other = scope.spawn(move || {
                        BEFORE_RESUME_PUBLICATION.with(|hook| *hook.borrow_mut() = Some(held));
                        start(eng, "fork-one")
                    });
                    admitted.recv_timeout(REACHED_WITHIN).unwrap();
                    let imported = import(eng, target, &work);
                    publish.send(()).unwrap();
                    let started = other.join().unwrap();
                    assert!(started.ok, "{started:?}");
                    imported
                })
            }
            _ => {
                let (held, copying, copy) = pause();
                std::thread::scope(|scope| {
                    let eng = &*eng;
                    let importing = scope.spawn(move || {
                        crate::engine::follow::BEFORE_IMPORT_COPY.with(|hook| *hook.borrow_mut() = Some(held));
                        import(eng, target, &work)
                    });
                    copying.recv_timeout(REACHED_WITHIN).unwrap();
                    let _ = choose(eng, "fork-one", Some(REPORTED));
                    copy.send(()).unwrap();
                    importing.join().unwrap()
                })
            }
        };
        let agents = eng.db.list_stored_agents(Some("site")).unwrap();
        let owners: Vec<_> =
            agents.iter().filter(|agent| agent.lineage.conversation_id.as_deref().or(agent.manifest.conversation_id.as_deref()) == Some(REPORTED)).map(|agent| agent.manifest.handle.clone()).collect();
        if !imported.ok {
            assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.unsure, Some(marking), "a refused import settles nothing");
            assert!(!agents.iter().any(|agent| agent.manifest.handle == "new-one"), "a refused import makes no agent");
        }
        outcomes.push((how, target, imported.error_code, owners));
    }
    let refused = || Some("not_its_conversation".to_owned());
    let theirs = || vec!["fork-one".to_owned()];
    assert_eq!(
        outcomes,
        [
            ("recorded", "b-1", refused(), theirs()),
            ("recorded", "new-one", refused(), theirs()),
            ("starting", "b-1", refused(), theirs()),
            ("chosen while importing", "b-1", None, vec!["b-1".to_owned()]),
        ]
    );
}

#[test]
fn harness_fix5_an_unsure_notice_is_told_while_its_marking_stands() {
    let mut outcomes = Vec::new();
    for by in ["another report", "an import"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_record(&eng, &work, REPORTED);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let caller = agent_caller(&eng, "site", "b-1");
        let unproven = |id: &str| serde_json::json!({"hook_event_name":"SessionStart","source":"startup","session_id":id});
        let (telling, arrival, release) = pause();
        let standing = std::thread::scope(|scope| {
            let (eng, work, first, second) = (&*eng, &work, caller.clone(), caller.clone());
            let told = scope.spawn(move || {
                crate::engine::follow::BEFORE_UNSURE_TOLD.with(|hook| *hook.borrow_mut() = Some(telling));
                hooked(eng, &first, CliKind::Claude, unproven("first-report"));
            });
            arrival.recv_timeout(REACHED_WITHIN).unwrap();
            if by == "an import" {
                stop(eng, "b-1");
            }
            // The other change either waits for the notice or is done with its write.
            let (moved, came) = std::sync::mpsc::channel();
            let other = scope.spawn(move || {
                let waits = moved.clone();
                crate::engine::follow::STARTS_CONTENDED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || waits.send(()).unwrap())));
                if by == "an import" {
                    let imported = import(eng, "b-1", work);
                    assert!(imported.ok, "{imported:?}");
                } else {
                    hooked(eng, &second, CliKind::Claude, unproven("second-report"));
                }
                let _ = moved.send(());
            });
            came.recv_timeout(REACHED_WITHIN).unwrap();
            let standing = eng.db.get_agent("site", "b-1").unwrap().lineage.unsure.and_then(|unsure| unsure.reported);
            release.send(()).unwrap();
            told.join().unwrap();
            other.join().unwrap();
            standing
        });
        outcomes.push((by, standing));
    }
    let first = Some("first-report".to_owned());
    assert_eq!(outcomes, [("another report", first.clone()), ("an import", first)]);
}

/// A Codex record of `id` whose first line is a valid header over the 32 MiB a record may be.
fn oversized_codex_record(path: &Path, work: &Path, id: &str) {
    let mut record = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":work}}).to_string().into_bytes();
    record.resize(33 << 20, b' ');
    record.push(b'\n');
    std::fs::write(path, record).unwrap();
}

#[test]
fn harness_fix5_an_oversized_codex_header_is_not_read_whole() {
    let mut outcomes = Vec::new();
    for replaced_after_stop in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
        let path = codex_record(&eng, &work, RECORDED);
        current(&eng, RECORDED);
        if !replaced_after_stop {
            oversized_codex_record(&path, &work, RECORDED);
            let (_, preview) = preview_to_claude(&eng);
            outcomes.push(("offered", preview.handover.unwrap().recorded.unwrap().readable));
            continue;
        }
        let (choice, preview) = preview_to_claude(&eng);
        crate::engine::change_harness::AFTER_HANDOVER_PATHS.with(|hook| *hook.borrow_mut() = Some(Box::new(move || oversized_codex_record(&path, &work, RECORDED))));
        let changed = confirm_claude(&eng, choice, preview, Some(HandoverChoice::Recorded));
        outcomes.push(("handed over", changed.ok));
    }
    assert_eq!(outcomes, [("offered", false), ("handed over", false)]);
}

#[test]
fn harness_fix5_a_fresh_session_is_not_given_a_replaced_record() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    let path = codex_record(&eng, &work, RECORDED);
    let another = codex_record(&eng, &work, REPORTED);
    current(&eng, RECORDED);
    crate::engine::handover_copy::BEFORE_COPY_OPEN.with(|hook| *hook.borrow_mut() = Some(Box::new(move || std::fs::rename(another, path).unwrap())));
    let old = eng.db.get_agent("site", "b-1").unwrap();
    let mut held = eng.hold_run_queued("site", "b-1", RunWork::Restart);
    let handed = eng.fresh_same_harness_handover(old, &eng.own_person(), &mut held);
    drop(held);
    assert_eq!(handed.map(|_| ()).map_err(|(code, _)| code), Err("handover_copy".to_owned()));
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!(now.lineage.conversation_id.as_deref(), Some(RECORDED));
    assert!(now.lineage.left.is_empty(), "{:?}", now.lineage.left);
    assert!(!eng.db.handover_pending("site", "b-1").unwrap());
}

/// Codex's field at rest, and as it works.
const CODEX_AT_REST: &str =
    "────────────────────────────────────────\n› Ask Codex to do anything\n────────────────────────────────────────\n  GPT-5.5 default · /made-up/work\n  ← for agents · ? for shortcuts";
const CODEX_WORKING: &str = "› Sort the pears\n\n• Working (1s • esc to interrupt)\n\n────────────────────────────────────────\n› Ask Codex to do anything\n────────────────────────────────────────\n  GPT-5.5 default · /made-up/work\n  ← for agents · ? for shortcuts";

/// Antigravity's.
const AGY_AT_REST: &str = "────────────────────────────────────────\n>\n────────────────────────────────────────\n? for shortcuts     auto · Gemini 4 Neon · low\n";
const AGY_WORKING: &str = "> Sort the pears\n⣷  Generating...\n────────────────────────────────────────\n>\n────────────────────────────────────────\nesc to cancel\n";

/// A stand-in that answers its harness's probes with `answer` (`exit 2`: it has no such
/// option) and otherwise runs `script`. (Its rules name `oa --help`: whole arguments alone.)
fn probed(answer: &str, script: &str) -> String {
    format!("for arg; do case \"$arg\" in --version|--help) {answer};; esac; done\n{script}")
}

/// A stand-in that draws what [`show`] gives it, keeps the file [`holds`] names open (and with
/// it the one its folder's `hold-too` names, where that is there), and ends once there is an
/// `end` in its folder.
fn draws_and_holds() -> String {
    draws_and_holds_with_probe("exit 2")
}

fn draws_and_holds_with_probe(answer: &str) -> String {
    let holds = "( while [ ! -f \"$PWD/hold\" ]; do sleep 0.05; done; if [ -f \"$PWD/hold-too\" ]; then exec 4<\"$(cat \"$PWD/hold-too\")\"; fi; exec 3<\"$(cat \"$PWD/hold\")\"; : > \"$PWD/holding\"; exec sleep 3600 ) &";
    let ends = "( while [ ! -f \"$PWD/end\" ]; do sleep 0.05; done; kill 0 ) &";
    probed(answer, &format!("{holds}\n{ends}\n{SHOWS}"))
}

/// The stand-in opens `record`, as a harness does the conversation it is in.
fn holds(work: &Path, record: &Path) {
    std::fs::write(work.join("hold.part"), record.as_os_str().as_encoded_bytes()).unwrap();
    std::fs::rename(work.join("hold.part"), work.join("hold")).unwrap();
    until("its conversation is open", 30, &|| work.join("holding").is_file());
}

fn state_of(eng: &ArmadaEngine) -> AgentState {
    eng.db.get_agent("site", "b-1").unwrap().state
}

/// b-1, an Antigravity agent resumed in RECORDED, in the middle of its first turn.
fn agy_in_its_first_turn(eng: &Arc<ArmadaEngine>, dir: &Path) -> PathBuf {
    let work = with_fake_claude(eng, dir, &draws_and_holds(), Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Antigravity, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Antigravity).unwrap();
    for id in [RECORDED, REPORTED] {
        agy_record(eng, dir, &work, id, false);
    }
    current(eng, RECORDED);
    show(&work, 0, AGY_AT_REST);
    let started = start(eng, "b-1");
    assert!(started.ok, "{started:?}");
    until("its prompt is seen", 30, &|| state_of(eng) == AgentState::Idle);
    show(&work, 1, AGY_WORKING);
    until("its turn is under way", 30, &|| state_of(eng) == AgentState::Working);
    work
}

#[test]
fn harness_fix6_a_start_waits_for_a_fork_it_could_not_settle() {
    let mut outcomes = Vec::new();
    for fails in ["reading its record", "marking it"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_branch_record(&eng, &work);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let untold = eng.hold_end_tells();
        hold_branch(&eng, Instant::now());
        ends_by_itself(&eng);
        if fails == "marking it" {
            refuse_saves_until_resumed(&eng);
        } else {
            crate::engine::follow::AFTER_BRANCH_TAKEN.with(|hook| *hook.borrow_mut() = Some(Box::new(|| crate::db::AGENT_READS_FAIL.set(1))));
        }
        let first = start(&eng, "b-1");
        allow_saves(eng.db.path());
        let again = start(&eng, "b-1");
        drop(untold);
        outcomes.push((fails, first.error_code, again.error_code));
    }
    let asked = || Some("conversation_to_choose".to_owned());
    assert_eq!(outcomes, [("reading its record", Some("busy".to_owned()), asked()), ("marking it", Some("db_error".to_owned()), asked())]);
}

#[test]
fn harness_fix6_a_fork_heard_as_the_next_start_is_admitted_is_asked_about() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_branch_record(&eng, &work);
    current(&eng, RECORDED);
    assert!(start(&eng, "b-1").ok);
    let untold = eng.hold_end_tells();
    let fork = fork_heard(&eng, Instant::now());
    ends_by_itself(&eng);
    let (contended, waiting) = std::sync::mpsc::channel();
    let admitting = eng.lock_conversation_starts();
    let started = std::thread::scope(|scope| {
        let eng = &*eng;
        let next = scope.spawn(move || {
            crate::engine::follow::STARTS_CONTENDED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || contended.send(()).unwrap())));
            start(eng, "b-1")
        });
        // The start has settled what was held, and its last run's report comes now.
        waiting.recv_timeout(REACHED_WITHIN).unwrap();
        eng.with_run(&("site".to_owned(), "b-1".to_owned()), |marks| marks.branch = Some(fork));
        drop(admitting);
        next.join().unwrap()
    });
    drop(untold);
    assert_eq!(started.error_code.as_deref(), Some("conversation_to_choose"), "{started:?}");
    let unsure = eng.db.get_agent("site", "b-1").unwrap().lineage.unsure;
    assert_eq!(unsure.and_then(|unsure| unsure.reported).as_deref(), Some(REPORTED));
}

#[test]
fn harness_fix6_an_unheard_clear_is_asked_about_though_it_cannot_be_marked() {
    let mut outcomes = Vec::new();
    for fails in ["marking it", "reading it back"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        let cleared = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), REPORTED);
        std::fs::write(cleared, format!("{}\n", serde_json::json!({"type":"derived-from","sessions":[{"id":RECORDED,"via":"clear"}]}))).unwrap();
        current(&eng, RECORDED);
        eng.db.update_agent("site", "b-1", |agent| agent.lineage.conversation_since_ms = Some(0)).unwrap();
        if fails == "marking it" {
            refuse_saves_until_resumed(&eng);
        } else {
            crate::engine::follow::AFTER_UNSURE_MARKED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| crate::db::AGENT_READS_FAIL.set(2))));
        }
        let started = start(&eng, "b-1");
        crate::db::AGENT_READS_FAIL.set(0);
        allow_saves(eng.db.path());
        outcomes.push((fails, started.error_code));
    }
    let asked = || Some("conversation_to_choose".to_owned());
    assert_eq!(outcomes, [("marking it", asked()), ("reading it back", asked())]);
}

#[test]
fn harness_fix6_an_oversized_foreign_codex_header_is_not_resumed() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, &probed("exit 2", "exec sleep 3600"), Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    let elsewhere = dir.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let path = codex_record(&eng, &work, RECORDED);
    oversized_codex_record(&path, &elsewhere, RECORDED);
    current(&eng, RECORDED);
    let started = start(&eng, "b-1");
    assert_eq!(started.error_code.as_deref(), Some("not_its_conversation"), "{started:?}");
    assert!(eng.ptys.get("site", "b-1").is_none());
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(RECORDED), "a person can still choose");
}

#[test]
fn harness_fix6_a_codex_header_as_long_as_is_read_is_read_to_its_end() {
    let mut outcomes = Vec::new();
    for (how, rest) in [("ends there", ""), ("goes on", " \n")] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
        let path = codex_record(&eng, &work, RECORDED);
        let mut record = serde_json::json!({"type":"session_meta","payload":{"id":RECORDED,"cwd":work}}).to_string().into_bytes();
        record.resize(crate::conversations::RECORD_BYTES, b' ');
        record.extend_from_slice(rest.as_bytes());
        std::fs::write(&path, record).unwrap();
        current(&eng, RECORDED);
        let (choice, preview) = preview_to_claude(&eng);
        let readable = preview.handover.as_ref().unwrap().recorded.as_ref().unwrap().readable;
        let handed = readable && confirm_claude(&eng, choice, preview, Some(HandoverChoice::Recorded)).ok;
        outcomes.push((how, readable, handed));
    }
    assert_eq!(outcomes, [("ends there", true, true), ("goes on", false, false)]);
}

#[test]
fn harness_fix6_an_import_that_cannot_read_the_agent_changes_nothing() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    current(&eng, RECORDED);
    let before = eng.db.get_agent("site", "b-1").unwrap();
    let (home, folder) = (eng.home_dir.to_string_lossy().into_owned(), work.to_string_lossy().into_owned());
    crate::db::AGENT_READS_FAIL.set(1);
    let imported = eng.session_import(&CallerContext::operator(), "site", "b-1", CliKind::Claude, &home, REPORTED, &folder, None);
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!((now.manifest.parent_handle, now.lineage), (before.manifest.parent_handle, before.lineage), "the agent's own settings stand");
    assert_eq!(imported.map(|_| ()).map_err(|(code, _)| code), Err("busy".to_owned()));
}

#[test]
fn harness_fix6_a_refused_import_leaves_a_waiting_start() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    eng.hold_clock();
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    current(&eng, RECORDED);
    neighbour(&eng, CliKind::Claude, &work);
    assert!(choose(&eng, "fork-one", Some(REPORTED)).ok);
    let caller = CallerContext::operator();
    let waiting = eng.start_after_shared_server(eng.db.get_agent("site", "b-1").unwrap(), Duration::from_secs(60), &caller, None, &eng.actor_of(&caller, None), None);
    assert!(waiting.is_ok(), "{waiting:?}");
    let waits = || {
        let now = eng.db.get_agent("site", "b-1").unwrap();
        (now.state.clone(), eng.view_of(&now).start_waits.is_some())
    };
    let refused = import(&eng, "b-1", &work);
    let kept = waits();
    // Imported for real, its conversation is chosen again and the start that waited goes.
    assert!(choose(&eng, "fork-one", None).ok);
    let imported = import(&eng, "b-1", &work);
    assert!(imported.ok, "{imported:?}");
    assert_eq!((refused.error_code.as_deref(), kept, waits()), (Some("not_its_conversation"), (AgentState::Starting, true), (AgentState::Stopped, false)));
}

#[test]
fn harness_fix6_the_watch_records_a_conversation_no_other_agent_has() {
    // Codex discovers the rollout after another agent chooses it or reserves it for import.
    // Antigravity checks for an import at the end of its turn.
    for (cli, taken, reserved) in [(CliKind::Codex, true, false), (CliKind::Codex, true, true), (CliKind::Antigravity, true, true), (CliKind::Antigravity, false, false)] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let script = if cli == CliKind::Codex && reserved { draws_and_holds_with_probe("echo 'codex-cli 0.174.0'; exit 0") } else { draws_and_holds() };
        let work = with_fake_claude(&eng, &dir, &script, Default::default(), vec![]);
        eng.agy_auth.override_cli(cli, dir.join("fake-claude"));
        eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = cli).unwrap();
        neighbour(&eng, cli, &work);
        let (at_rest, working) = if cli == CliKind::Codex { (CODEX_AT_REST, CODEX_WORKING) } else { (AGY_AT_REST, AGY_WORKING) };
        show(&work, 0, at_rest);
        let started = start(&eng, "b-1");
        assert!(started.ok, "{started:?}");
        until("its prompt is seen", 30, &|| state_of(&eng) == AgentState::Idle);
        let store = eng.store_of(&eng.db.get_agent("site", "b-1").unwrap().manifest);
        let _importing = reserved.then(|| eng.claim_conversation(&mut eng.lock_conversation_starts(), cli, REPORTED, ("site".into(), "fork-one".into())));
        let record = if cli == CliKind::Codex {
            let path = store.codex_sessions().join(format!("2026/12/23/rollout-2026-12-23T00-00-00-{REPORTED}.jsonl"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{}\n", serde_json::json!({"type":"session_meta","payload":{"id":REPORTED,"cwd":work}}))).unwrap();
            if reserved {
                assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.started_with.unwrap().codex_hooks);
                let report = serde_json::json!({"hook_event_name":"SessionStart","source":"startup","session_id":REPORTED,"transcript_path":path});
                hooked(&eng, &agent_caller(&eng, "site", "b-1"), cli, report);
                assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.is_none());
            } else {
                let chosen = choose(&eng, "fork-one", Some(REPORTED));
                assert!(chosen.ok, "{chosen:?}");
            }
            path
        } else {
            // (Past its first moments, when it is looked for at each look.)
            eng.with_run(&("site".to_owned(), "b-1".to_owned()), |marks| marks.since = marks.since.checked_sub(CONVERSATION_LOOKED_FOR_AT_START).unwrap());
            agy_record(&eng, &dir, &work, REPORTED, false);
            store.agy().join("presence").join(format!("{REPORTED}.lock"))
        };
        if cli == CliKind::Codex {
            // Wait for the watch to discover the open rollout, even if the hook already declined it.
            eng.found_hold.hold(("site".into(), "b-1".into()));
            let _held = Release(&eng.found_hold);
            holds(&work, &record);
            assert!(eng.found_hold.reached(60));
        } else {
            holds(&work, &record);
        }
        show(&work, 1, working);
        until("its turn is under way", 30, &|| state_of(&eng) == AgentState::Working);
        show(&work, 2, at_rest);
        until("the turn's end is saved", 30, &|| state_of(&eng) == AgentState::Idle);
        let recorded = eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id;
        let unrecorded = events_of(&eng, EventKind::DaemonNotice).into_iter().find(|event| event.handle.as_deref() == Some("b-1") && event.payload["conversation_unsure"] == true);
        let whose = unrecorded.is_some_and(|event| event.payload["why"].as_str().unwrap().contains("site/fork-one"));
        assert_eq!(recorded.as_deref(), (!taken).then_some(REPORTED), "{cli:?}, reserved {reserved}");
        assert_eq!(whose, taken, "{cli:?}, reserved {reserved}");
    }
}

/// Let the old look finish after the replacement is admitted. Read the result
/// once the watcher has reported the exit, before the new run is published.
fn replace_during_look(eng: &ArmadaEngine, held: Release<'_>) -> SessionLineage {
    let id = eng.ptys.get("site", "b-1").unwrap().pty_id.clone();
    let finished = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (at_publication, ready, publish) = pause();
        let next = scope.spawn(move || {
            BEFORE_RESUME_PUBLICATION.with(|hook| *hook.borrow_mut() = Some(at_publication));
            start(eng, "b-1")
        });
        // wait_previous_exit wakes the PTY watchers after registering this
        // terminal. Its reader must finish the held look to report the exit.
        let registration = scope.spawn(|| {
            let _release = held;
            loop {
                let seen = eng.ptys.joined();
                if eng.end_tells.state.lock().unwrap().replacing.contains_key(&id) {
                    return true;
                }
                if finished.load(Ordering::Acquire) {
                    return false;
                }
                eng.ptys.wait_for_another(seen);
            }
        });
        let reached = ready.recv_timeout(REACHED_WITHIN);
        // A refused start or a timeout must release the waiting thread too.
        finished.store(true, Ordering::Release);
        eng.ptys.wake_watchers();
        let registered = registration.join().unwrap();
        let before = reached.is_ok().then(|| eng.db.get_agent("site", "b-1").unwrap().lineage);
        let _ = publish.send(());
        let started = next.join().unwrap();
        assert!(registered && reached.is_ok() && started.ok, "replacement of {id} registered {registered}, before publication {reached:?}, start {started:?}");
        before.unwrap()
    })
}

#[test]
fn harness_fix6_the_watch_follows_nothing_onto_a_replacement() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = agy_in_its_first_turn(&eng, &dir);
    let store = eng.store_of(&eng.db.get_agent("site", "b-1").unwrap().manifest);
    holds(&work, &store.agy().join("presence").join(format!("{REPORTED}.lock")));
    let untold = eng.hold_end_tells();
    eng.turn_end_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.turn_end_hold);
    show(&work, 2, AGY_AT_REST);
    assert!(eng.turn_end_hold.reached(60), "its turn's end wasn't looked at");
    // The watch has read what the run holds. The run ends, and another start is admitted.
    ends_by_itself(&eng);
    let at_admission = replace_during_look(&eng, held);
    drop(untold);
    assert_eq!((at_admission.conversation_id.as_deref(), at_admission.unsure), (Some(RECORDED), None));
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(RECORDED));
    let told: Vec<_> =
        events_of(&eng, EventKind::DaemonNotice).into_iter().filter(|event| event.payload["to"] == REPORTED || event.payload["reported"] == REPORTED).map(|event| event.summary).collect();
    assert!(told.is_empty() && events_of(&eng, EventKind::ResumeMismatch).is_empty(), "{told:?}");
}

#[test]
fn harness_fix6_an_ended_runs_resume_is_not_called_unproven() {
    let unproven = |eng: &Arc<ArmadaEngine>| events_of(eng, EventKind::DaemonNotice).iter().filter(|event| event.payload["resume_unproven"] == true).count();
    let mut outcomes = Vec::new();
    {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = agy_in_its_first_turn(&eng, &dir);
        eng.stage2_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.stage2_hold);
        show(&work, 2, AGY_AT_REST);
        assert!(eng.stage2_hold.reached(60), "its turn's end wasn't looked at");
        ends_by_itself(&eng);
        drop(held);
        until("its end is told", 30, &|| matches!(state_of(&eng), AgentState::Exited { .. }));
        outcomes.push(("ended before it was looked at", unproven(&eng)));
    }
    {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = prepare_agy(&eng, &dir);
        agy_record(&eng, &dir, &work, RECORDED, false);
        assert!(start(&eng, "b-1").ok);
        let (agent, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng));
        let (telling, arrival, release) = pause();
        std::thread::scope(|scope| {
            let eng = &*eng;
            let look = scope.spawn(move || {
                crate::engine::follow::BEFORE_UNPROVEN_TOLD.with(|hook| *hook.borrow_mut() = Some(telling));
                save_held_resume(eng, &agent, &[], run.as_ref().unwrap())
            });
            arrival.recv_timeout(REACHED_WITHIN).unwrap();
            stop(eng, "b-1");
            assert!(start(eng, "b-1").ok);
            release.send(()).unwrap();
            assert!(look.join().unwrap().is_none());
        });
        outcomes.push(("replaced as it was told", unproven(&eng)));
    }
    assert_eq!(outcomes, [("ended before it was looked at", 0), ("replaced as it was told", 0)]);
}

#[test]
fn harness_fix6_a_late_mismatch_leaves_a_persons_choice_alone() {
    let mut outcomes = Vec::new();
    for before in ["saved", "told"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        // Asked for RECORDED, it goes on in REPORTED, whose record turns out to be of its own.
        hooked(&eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"resume","session_id":REPORTED}));
        assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
        claude_record(&eng, &work, REPORTED);
        let (held, arrival, release) = pause();
        std::thread::scope(|scope| {
            let eng = &*eng;
            let turn = scope.spawn(move || {
                let at = if before == "saved" { &crate::engine::follow::BEFORE_MISMATCH_SAVED } else { &crate::engine::follow::BEFORE_MISMATCH_TOLD };
                at.with(|hook| *hook.borrow_mut() = Some(held));
                hooked(eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":"Go on","session_id":REPORTED}));
            });
            arrival.recv_timeout(REACHED_WITHIN).unwrap();
            stop(eng, "b-1");
            // The person's choice either waits for the notice or is made before it.
            let (moved, came) = std::sync::mpsc::channel();
            let choice = scope.spawn(move || {
                let waits = moved.clone();
                crate::engine::follow::STARTS_CONTENDED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || waits.send(()).unwrap())));
                let chosen = choose(eng, "b-1", Some(REPORTED));
                let _ = moved.send(());
                chosen
            });
            came.recv_timeout(REACHED_WITHIN).unwrap();
            release.send(()).unwrap();
            turn.join().unwrap();
            let chosen = choice.join().unwrap();
            assert!(chosen.ok, "{chosen:?}");
        });
        let chosen = events_of(&eng, EventKind::DaemonNotice).into_iter().rfind(|event| event.payload["to"] == REPORTED).unwrap().seq;
        let after = events_of(&eng, EventKind::ResumeMismatch).iter().filter(|event| event.seq > chosen).count();
        outcomes.push((before, state_of(&eng), after));
    }
    assert_eq!(outcomes, [("saved", AgentState::Stopped, 0), ("told", AgentState::Stopped, 0)]);
}

#[test]
fn harness_fix6_codexs_first_report_is_kept_till_its_start_is_saved() {
    let mut outcomes = Vec::new();
    // Whether its last run had the daemon's hooks, and whether this one has.
    for (before, given) in [(false, true), (true, true), (true, false)] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        eng.hold_clock();
        let takes = if given { "echo 'codex-cli 0.174.0'; exit 0" } else { "exit 2" };
        let work = with_fake_claude(&eng, &dir, &probed(takes, "exec sleep 3600"), Default::default(), vec![]);
        eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
        eng.db
            .update_agent("site", "b-1", |agent| {
                agent.manifest.cli = CliKind::Codex;
                agent.lineage.started_with = Some(olo_armada_proto::StartedWith { codex_hooks: before, ..Default::default() });
            })
            .unwrap();
        let path = codex_record(&eng, &work, REPORTED);
        eng.start_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.start_hold);
        std::thread::scope(|scope| {
            let new = {
                let eng = &*eng;
                scope.spawn(move || start(eng, "b-1"))
            };
            assert!(eng.start_hold.reached(60));
            hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","source":"startup","session_id":REPORTED,"transcript_path":path}));
            drop(held);
            let started = new.join().unwrap();
            assert!(started.ok, "{started:?}");
        });
        outcomes.push(((before, given), eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id));
    }
    let taken = || Some(REPORTED.to_owned());
    assert_eq!(outcomes, [((false, true), taken()), ((true, true), taken()), ((true, false), None)]);
}

#[test]
fn harness_fix6_a_start_answers_with_what_its_first_report_said() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    let pushes = eng.subscribe_push();
    eng.start_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.start_hold);
    let started = std::thread::scope(|scope| {
        let new = {
            let eng = &*eng;
            scope.spawn(move || start(eng, "b-1"))
        };
        assert!(eng.start_hold.reached(60));
        hooked(&eng, &harness_of_run(&eng), CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"clear","session_id":REPORTED}));
        drop(held);
        new.join().unwrap()
    });
    let Some(ResponseData::Agent(answered)) = started.data else { panic!("{started:?}") };
    let told: Vec<_> = pushes
        .try_iter()
        .filter_map(|push| if let ServerPush::AgentUpdated(agent) = push { Some(agent) } else { None })
        .filter(|agent| agent.handle == "b-1")
        .map(|agent| agent.lineage.conversation_id)
        .collect();
    assert_eq!((answered.lineage.conversation_id.as_deref(), told.last().cloned().flatten().as_deref()), (Some(REPORTED), Some(REPORTED)), "{told:?}");
}

#[test]
fn harness_fix6_first_codex_hook_takes_a_conversation_another_agent_left() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, &probed("exit 2", "exec sleep 3600"), Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    let path = codex_record(&eng, &work, REPORTED);
    neighbour(&eng, CliKind::Codex, &work);
    for id in [Some(REPORTED), None] {
        let chosen = choose(&eng, "fork-one", id);
        assert!(chosen.ok, "{chosen:?}");
    }
    assert!(eng.db.get_agent("site", "fork-one").unwrap().lineage.prior_session_ids.iter().any(|id| id == REPORTED));
    assert!(start(&eng, "b-1").ok);
    eng.db.update_agent("site", "b-1", |agent| agent.lineage.started_with.as_mut().unwrap().codex_hooks = true).unwrap();
    hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":path}));
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
}

/// b-1, of `cli`, in its first turn's conversation REPORTED, which the watch finds and waits
/// before it records it. `eng.found_hold` holds it there.
fn found_and_held(eng: &Arc<ArmadaEngine>, dir: &Path, cli: CliKind) {
    let work = with_fake_claude(eng, dir, &draws_and_holds(), Default::default(), vec![]);
    eng.agy_auth.override_cli(cli, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = cli).unwrap();
    neighbour(eng, cli, &work);
    let (at_rest, working) = if cli == CliKind::Codex { (CODEX_AT_REST, CODEX_WORKING) } else { (AGY_AT_REST, AGY_WORKING) };
    show(&work, 0, at_rest);
    let started = start(eng, "b-1");
    assert!(started.ok, "{started:?}");
    until("its prompt is seen", 30, &|| state_of(eng) == AgentState::Idle);
    let store = eng.store_of(&eng.db.get_agent("site", "b-1").unwrap().manifest);
    eng.found_hold.hold(("site".into(), "b-1".into()));
    if cli == CliKind::Codex {
        // Found at a look in the run's first moments.
        let day = store.codex_sessions().join("2026/12/23");
        std::fs::create_dir_all(&day).unwrap();
        let record = day.join(format!("rollout-2026-12-23T00-00-00-{REPORTED}.jsonl"));
        std::fs::write(&record, format!("{}\n", serde_json::json!({"type":"session_meta","payload":{"id":REPORTED,"cwd":work}}))).unwrap();
        holds(&work, &record);
    } else {
        // Found at a turn's end, past those moments.
        eng.with_run(&("site".to_owned(), "b-1".to_owned()), |marks| marks.since = marks.since.checked_sub(CONVERSATION_LOOKED_FOR_AT_START).unwrap());
        agy_record(eng, dir, &work, REPORTED, false);
        holds(&work, &store.agy().join("presence").join(format!("{REPORTED}.lock")));
        show(&work, 1, working);
        until("its turn is under way", 30, &|| state_of(eng) == AgentState::Working);
        show(&work, 2, at_rest);
    }
    assert!(eng.found_hold.reached(60), "its conversation wasn't found");
}

/// The watch, let go, has done with the look it was held in.
fn looked(eng: &ArmadaEngine, held: Release<'_>) {
    let tick = eng.monitor_heartbeat_ms.load(Ordering::Relaxed);
    drop(held);
    until("the interrupted look completed", 30, &|| eng.monitor_heartbeat_ms.load(Ordering::Relaxed) > tick);
}

#[test]
fn harness_fix7_a_conversation_found_late_never_undoes_a_fresh_choice() {
    let mut outcomes = Vec::new();
    for (cli, next) in [(CliKind::Codex, "a person chose fresh"), (CliKind::Antigravity, "another start is admitted")] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let held = Release(&eng.found_hold);
        found_and_held(&eng, &dir, cli);
        let untold = eng.hold_end_tells();
        ends_by_itself(&eng);
        let after = if cli == CliKind::Codex {
            let chosen = choose(&eng, "b-1", None);
            assert!(chosen.ok, "{chosen:?}");
            looked(&eng, held);
            eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id
        } else {
            replace_during_look(&eng, held).conversation_id
        };
        drop(untold);
        outcomes.push((next, after));
    }
    assert_eq!(outcomes, [("a person chose fresh", None), ("another start is admitted", None)]);
}

#[test]
fn harness_fix7_a_replaced_runs_look_says_nothing_of_the_replacement() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let held = Release(&eng.found_hold);
    found_and_held(&eng, &dir, CliKind::Antigravity);
    stop(&eng, "b-1");
    let started = start(&eng, "b-1");
    assert!(started.ok, "{started:?}");
    let chosen = choose(&eng, "fork-one", Some(REPORTED));
    assert!(chosen.ok, "{chosen:?}");
    looked(&eng, held);
    let told: Vec<_> = events_of(&eng, EventKind::DaemonNotice).into_iter().filter(|event| event.payload["conversation_unsure"] == true).map(|event| event.summary).collect();
    let marked = eng.with_run(&("site".to_owned(), "b-1".to_owned()), |marks| marks.unsure_told);
    assert_eq!((told, marked), (vec![], false));
}

#[test]
fn harness_fix7_a_branch_that_cannot_be_saved_is_not_lost() {
    let mut outcomes = Vec::new();
    for case in ["its end heard last", "its fork heard last", "a fork of another, asked about when nothing can be saved"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec /bin/bash -c 'exec -a claude /bin/sleep 3600'", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_branch_record(&eng, &work);
        let of_another = case.starts_with("a fork of another");
        if of_another {
            let branch = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), REPORTED);
            let copied = std::fs::read_to_string(&branch).unwrap().replace(RECORDED, "another-conversation");
            std::fs::write(&branch, copied).unwrap();
        }
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        eng.hold_clock();
        let start_report = serde_json::json!({"hook_event_name":"SessionStart","source":"fork","session_id":REPORTED});
        let end_report = serde_json::json!({"hook_event_name":"SessionEnd","session_id":RECORDED});
        let (first, second) = if case == "its fork heard last" { (end_report, start_report) } else { (start_report, end_report) };
        if of_another {
            refuse_saves(&eng);
        }
        hooked(&eng, &caller, CliKind::Claude, first);
        if of_another {
            allow_saves(eng.db.path());
        } else {
            refuse_saves(&eng);
        }
        hooked(&eng, &caller, CliKind::Claude, second);
        allow_saves(eng.db.path());
        let untold = eng.hold_end_tells();
        ends_by_itself(&eng);
        let next = start(&eng, "b-1");
        drop(untold);
        let lineage = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((case, next.error_code, lineage.conversation_id, lineage.unsure.and_then(|unsure| unsure.reported)));
    }
    // Both its halves were heard: the next start goes on in it. Another's copy is asked about.
    let (recorded, reported) = (|| Some(RECORDED.to_owned()), || Some(REPORTED.to_owned()));
    assert_eq!(
        outcomes,
        [
            ("its end heard last", None, reported(), None),
            ("its fork heard last", None, reported(), None),
            ("a fork of another, asked about when nothing can be saved", Some("conversation_to_choose".to_owned()), recorded(), reported()),
        ]
    );
}

#[test]
fn harness_fix7_an_unsure_conversation_is_told_though_its_first_telling_failed() {
    let mut outcomes = Vec::new();
    for fails in ["reading the agent", "writing its notice"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_branch_record(&eng, &work);
        current(&eng, RECORDED);
        assert!(start(&eng, "b-1").ok);
        let untold = eng.hold_end_tells();
        hold_branch(&eng, Instant::now());
        ends_by_itself(&eng);
        let pushes = eng.subscribe_push();
        let events = rusqlite::Connection::open(eng.db.path()).unwrap();
        if fails == "reading the agent" {
            crate::engine::follow::BEFORE_UNSURE_TOLD.with(|hook| *hook.borrow_mut() = Some(Box::new(|| crate::db::AGENT_READS_FAIL.set(1))));
        } else {
            events
                .execute_batch("CREATE TRIGGER refuse_notice BEFORE INSERT ON events WHEN NEW.payload_json LIKE '%conversation_to_choose%' BEGIN SELECT RAISE(ABORT, 'failed notice'); END;")
                .unwrap();
        }
        // The notices kept, those pushed, and whether the agent was shown with its question.
        let told = || {
            let kept = events_of(&eng, EventKind::DaemonNotice).iter().filter(|event| event.payload["conversation_to_choose"] == true).count();
            let (mut pushed, mut shown) = (0, false);
            for push in pushes.try_iter() {
                match push {
                    ServerPush::Event(event) if event.payload["conversation_to_choose"] == true => pushed += 1,
                    ServerPush::AgentUpdated(agent) if agent.handle == "b-1" => shown |= agent.lineage.unsure.is_some(),
                    _ => {}
                }
            }
            (kept, pushed, shown)
        };
        let first = start(&eng, "b-1");
        crate::db::AGENT_READS_FAIL.set(0);
        assert!(!first.ok, "{first:?}");
        let at_first = told();
        events.execute_batch("DROP TRIGGER IF EXISTS refuse_notice").unwrap();
        let again = start(&eng, "b-1");
        drop(untold);
        let after = told();
        outcomes.push((fails, at_first, again.error_code, (after.0, after.1)));
    }
    let asked = || Some("conversation_to_choose".to_owned());
    assert_eq!(outcomes, [("reading the agent", (1, 1, true), asked(), (1, 0)), ("writing its notice", (0, 0, false), asked(), (1, 1))]);
}

#[test]
fn harness_fix7_a_codex_start_goes_by_the_rollout_of_its_own_name() {
    let mut outcomes = Vec::new();
    for beside in ["a copy naming its folder", "a copy naming another folder", "another of its name", "one whose name ends in its"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, &probed("exit 2", "printf 'Ready\\n'; exec sleep 3600"), Default::default(), vec![]);
        eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
        eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let sessions = eng.store_of(&eng.db.get_agent("site", "b-1").unwrap().manifest).codex_sessions();
        let day = sessions.join("2026/12/23");
        std::fs::create_dir_all(&day).unwrap();
        let record = day.join(format!("rollout-2026-12-23T00-00-00-{RECORDED}.jsonl"));
        let of = |path: &Path, id: &str, folder: &Path| std::fs::write(path, format!("{}\n", serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":folder}}))).unwrap();
        let naming = |path: &Path, folder: &Path| of(path, RECORDED, folder);
        match beside {
            "a copy naming its folder" => {
                naming(&sessions.join(format!("{RECORDED}-copy.jsonl")), &work);
                oversized_codex_record(&record, &elsewhere, RECORDED);
            }
            "a copy naming another folder" => {
                naming(&sessions.join(format!("{RECORDED}-copy.jsonl")), &elsewhere);
                naming(&record, &work);
            }
            "another of its name" => {
                naming(&sessions.join(format!("rollout-2026-12-22T00-00-00-{RECORDED}.jsonl")), &work);
                naming(&record, &elsewhere);
            }
            _ => {
                let longer = format!("another-{RECORDED}");
                of(&day.join(format!("rollout-2026-12-23T00-00-00-{longer}.jsonl")), &longer, &work);
            }
        }
        current(&eng, RECORDED);
        let started = start(&eng, "b-1");
        outcomes.push((beside, started.error_code, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id));
    }
    let (refused, kept) = (|| Some("not_its_conversation".to_owned()), || Some(RECORDED.to_owned()));
    assert_eq!(
        outcomes,
        [
            ("a copy naming its folder", refused(), kept()),
            ("a copy naming another folder", None, kept()),
            ("another of its name", refused(), kept()),
            // (Another conversation's, so it has none: resumed as recorded, and that is said.)
            ("one whose name ends in its", None, kept()),
        ]
    );
}

#[test]
fn harness_fix7_an_import_that_fails_leaves_a_waiting_start() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    eng.hold_clock();
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    let caller = CallerContext::operator();
    let waiting = eng.start_after_shared_server(eng.db.get_agent("site", "b-1").unwrap(), Duration::from_secs(60), &caller, None, &eng.actor_of(&caller, None), None);
    assert!(waiting.is_ok(), "{waiting:?}");
    let waits = || {
        let now = eng.db.get_agent("site", "b-1").unwrap();
        (now.state.clone(), eng.view_of(&now).start_waits.is_some())
    };
    let uncopied = import(&eng, "b-1", &work);
    let after_copy = waits();
    claude_record(&eng, &work, REPORTED);
    refuse_saves(&eng);
    let unsaved = import(&eng, "b-1", &work);
    allow_saves(eng.db.path());
    let after_save = waits();
    let imported = import(&eng, "b-1", &work);
    assert!(imported.ok, "{imported:?}");
    let still = || (AgentState::Starting, true);
    assert_eq!((uncopied.error_code.as_deref(), after_copy), (Some("import_failed"), still()));
    assert_eq!((unsaved.error_code.as_deref(), after_save), (Some("db_error"), still()));
    assert_eq!(waits(), (AgentState::Stopped, false));
}

#[test]
fn harness_fix7_an_import_leaves_an_agent_made_meanwhile_as_it_is() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    claude_record(&eng, &work, REPORTED);
    current(&eng, RECORDED);
    let (held, copying, copy) = pause();
    let as_it_is = || {
        let agent = eng.db.get_agent("site", "new-one").unwrap();
        (serde_json::to_value(&agent.manifest).unwrap(), agent.lineage)
    };
    let (imported, made) = std::thread::scope(|scope| {
        let (eng, work) = (&*eng, &work);
        let importing = scope.spawn(move || {
            crate::engine::follow::BEFORE_IMPORT_COPY.with(|hook| *hook.borrow_mut() = Some(held));
            import(eng, "new-one", work)
        });
        copying.recv_timeout(REACHED_WITHIN).unwrap();
        create_read_only_branch(eng, "new-one");
        let made = as_it_is();
        copy.send(()).unwrap();
        (importing.join().unwrap(), made)
    });
    assert_eq!(as_it_is(), made, "the fork keeps its settings and its conversation");
    assert_eq!(imported.error_code.as_deref(), Some("exists"), "{imported:?}");
}

#[test]
fn harness_fix7_a_run_that_ended_is_not_said_to_hold_nothing() {
    let unproven = |eng: &Arc<ArmadaEngine>| events_of(eng, EventKind::DaemonNotice).iter().filter(|event| event.payload["resume_unproven"] == true).count();
    let mut outcomes = Vec::new();
    {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = agy_in_its_first_turn(&eng, &dir);
        eng.turn_end_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.turn_end_hold);
        show(&work, 2, AGY_AT_REST);
        assert!(eng.turn_end_hold.reached(60), "its turn's end wasn't looked at");
        ends_by_itself(&eng);
        drop(held);
        until("its end is told", 30, &|| matches!(state_of(&eng), AgentState::Exited { .. }));
        outcomes.push(("as what it held was read", unproven(&eng)));
    }
    {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = prepare_agy(&eng, &dir);
        agy_record(&eng, &dir, &work, RECORDED, false);
        assert!(start(&eng, "b-1").ok);
        let (agent, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng));
        let ending = Arc::clone(&eng);
        crate::engine::follow::BEFORE_UNPROVEN_TOLD.with(|hook| *hook.borrow_mut() = Some(Box::new(move || ends_by_itself(&ending))));
        save_held_resume(&eng, &agent, &[], run.as_ref().unwrap());
        outcomes.push(("as it was told", unproven(&eng)));
    }
    assert_eq!(outcomes, [("as what it held was read", 0), ("as it was told", 0)]);
}

#[test]
fn harness_fix7_codexs_first_report_is_told_and_outlives_its_run() {
    let mut outcomes = Vec::new();
    for ended in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        eng.hold_clock();
        let work = with_fake_claude(&eng, &dir, &probed("echo 'codex-cli 0.174.0'; exit 0", "exec sleep 3600"), Default::default(), vec![]);
        eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
        eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
        let path = codex_record(&eng, &work, REPORTED);
        let pushes = eng.subscribe_push();
        eng.start_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.start_hold);
        std::thread::scope(|scope| {
            let new = {
                let eng = &*eng;
                scope.spawn(move || start(eng, "b-1"))
            };
            assert!(eng.start_hold.reached(60));
            hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","source":"startup","session_id":REPORTED,"transcript_path":path}));
            if ended {
                ends_by_itself(&eng);
            }
            drop(held);
            let started = new.join().unwrap();
            assert!(started.ok, "{started:?}");
        });
        let told = pushes.try_iter().any(|push| matches!(push, ServerPush::AgentUpdated(agent) if agent.handle == "b-1" && agent.lineage.conversation_id.as_deref() == Some(REPORTED)));
        outcomes.push((ended, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id, told));
    }
    assert_eq!(outcomes, [(false, Some(REPORTED.to_owned()), true), (true, Some(REPORTED.to_owned()), true)]);
}

#[test]
fn harness_fix7_a_starts_reports_are_taken_in_the_order_they_came() {
    let mut outcomes = Vec::new();
    for cli in [CliKind::Claude, CliKind::Codex] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        eng.hold_clock();
        let script = if cli == CliKind::Codex { probed("echo 'codex-cli 0.174.0'; exit 0", "exec sleep 3600") } else { NAMED_CLAUDE.to_owned() };
        let work = with_fake_claude(&eng, &dir, &script, Default::default(), vec![]);
        if cli == CliKind::Codex {
            eng.agy_auth.override_cli(cli, dir.join("fake-claude"));
            eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = cli).unwrap();
        } else {
            claude_record(&eng, &work, RECORDED);
            current(&eng, RECORDED);
        }
        let report = |id: &str| {
            let path = (cli == CliKind::Codex).then(|| codex_record(&eng, &work, id));
            serde_json::json!({"hook_event_name":"SessionStart","source":if cli == CliKind::Codex { "startup" } else { "clear" },"session_id":id,"transcript_path":path})
        };
        let (first, second) = (report("first-report"), report(REPORTED));
        eng.start_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.start_hold);
        let (taking, arrival, release) = pause();
        std::thread::scope(|scope| {
            let new = {
                let eng = &*eng;
                scope.spawn(move || {
                    crate::engine::follow::BEFORE_EARLY_TAKEN.with(|hook| *hook.borrow_mut() = Some(taking));
                    start(eng, "b-1")
                })
            };
            assert!(eng.start_hold.reached(60));
            let caller = if cli == CliKind::Codex { agent_caller(&eng, "site", "b-1") } else { harness_of_run(&eng) };
            hooked(&eng, &caller, cli, first);
            drop(held);
            // The start is taking what came before it saved, and the next report comes.
            arrival.recv_timeout(REACHED_WITHIN).unwrap();
            hooked(&eng, &caller, cli, second);
            release.send(()).unwrap();
            let started = new.join().unwrap();
            assert!(started.ok, "{started:?}");
        });
        outcomes.push((cli, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id));
    }
    // Claude Code's last /clear is the conversation it is in. Codex's first report is its run's.
    assert_eq!(outcomes, [(CliKind::Claude, Some(REPORTED.to_owned())), (CliKind::Codex, Some("first-report".to_owned()))]);
}

/// A rollout of `id` under `sessions`, of December `day`, its first line saying `header`.
fn rollout(sessions: &Path, day: u32, id: &str, header: serde_json::Value) -> PathBuf {
    let path = sessions.join(format!("2026/12/{day}/rollout-2026-12-{day}T00-00-00-{id}.jsonl"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("{}\n", serde_json::json!({"type":"session_meta","payload":header}))).unwrap();
    path
}

/// b-1 a Codex agent, stopped: its folder, and the one its rollouts are in. The clock is held:
/// a start waits 3 s by it for its stand-in to say it takes the daemon's hooks.
fn codex_agent(eng: &Arc<ArmadaEngine>, dir: &Path) -> (PathBuf, PathBuf) {
    eng.hold_clock();
    let work = with_fake_claude(eng, dir, &probed("echo 'codex-cli 0.174.0'; exit 0", "printf 'Ready\\n'; exec sleep 3600"), Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
    let agent = eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    (work, eng.store_of(&agent.manifest).codex_sessions())
}

/// `folder` made, and whether its owner may read it.
fn readable(folder: &Path, may: bool) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(folder).unwrap();
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(if may { 0o700 } else { 0 })).unwrap();
}

/// Another file put at `record`'s path, which says all that one does.
fn put_another(record: &Path) {
    let other = record.with_extension("part");
    std::fs::copy(record, &other).unwrap();
    std::fs::rename(&other, record).unwrap();
}

#[test]
fn harness_fix8_a_choice_a_handover_and_a_start_tell_a_codex_record_the_same_way() {
    let mut outcomes = Vec::new();
    for case in ["one of a longer name beside it", "a backup named for it beside it", "a second link to it", "a folder that can't be read", "a thread's header", "a header with no id"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let header = match case {
            "a thread's header" => serde_json::json!({"id":RECORDED,"session_id":REPORTED,"cwd":work}),
            "a header with no id" => serde_json::json!({"cwd":work}),
            _ => serde_json::json!({"id":RECORDED,"cwd":work}),
        };
        let record = rollout(&sessions, 23, RECORDED, header);
        let day_before = sessions.join("2026/12/22");
        readable(&day_before, case != "a folder that can't be read");
        match case {
            "one of a longer name beside it" => {
                let longer = format!("another-{RECORDED}");
                rollout(&sessions, 23, &longer, serde_json::json!({"id":longer,"cwd":work}));
            }
            "a backup named for it beside it" => {
                std::fs::copy(&record, sessions.join(format!("backup-{RECORDED}.jsonl"))).unwrap();
            }
            "a second link to it" => std::fs::hard_link(&record, day_before.join(format!("rollout-2026-12-22T00-00-00-{RECORDED}.jsonl"))).unwrap(),
            _ => {}
        }
        current(&eng, RECORDED);
        let offered = preview_to_claude(&eng).1.handover.unwrap().recorded.unwrap().readable;
        let chosen = choose(&eng, "b-1", Some(RECORDED)).ok;
        let started = start(&eng, "b-1").ok;
        readable(&day_before, true);
        outcomes.push((case, offered, chosen, started));
    }
    assert_eq!(
        outcomes,
        [
            ("one of a longer name beside it", true, true, true),
            ("a backup named for it beside it", true, true, true),
            ("a second link to it", true, true, true),
            ("a folder that can't be read", false, false, false),
            ("a thread's header", false, false, false),
            ("a header with no id", false, false, false),
        ]
    );
}

/// Codex's REPORTED of the account's home, begun in `source_cwd`, imported for b-1.
fn import_codex(eng: &ArmadaEngine, source_cwd: &str) -> RpcReply {
    import_codex_from(eng, &eng.home_dir, source_cwd)
}

/// [`import_codex`], of another home's.
fn import_codex_from(eng: &ArmadaEngine, home: &Path, source_cwd: &str) -> RpcReply {
    operator(
        eng,
        Request::SessionImport {
            tree_id: "site".into(),
            handle: "b-1".into(),
            cli: CliKind::Codex,
            source_home: home.to_string_lossy().into_owned(),
            conversation_id: REPORTED.into(),
            source_cwd: source_cwd.into(),
            target_cwd: None,
        },
    )
}

#[test]
fn harness_fix8_a_codex_import_takes_its_own_record_and_leaves_one_to_resume() {
    let mut outcomes = Vec::new();
    for case in ["another's header", "another of its name there", "a folder there that can't be read", "the same file there by another path"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, _) = codex_agent(&eng, &dir);
        current(&eng, RECORDED);
        let agent = eng.db.update_agent("site", "b-1", |agent| drop(agent.manifest.env.insert("CODEX_HOME".into(), dir.join("its-codex").to_string_lossy().into_owned()))).unwrap();
        let there = eng.store_of(&agent.manifest).codex_sessions();
        let its = serde_json::json!({"id":REPORTED,"cwd":work});
        let source = rollout(&eng.home_dir.join(".codex/sessions"), 23, REPORTED, if case == "another's header" { serde_json::json!({"id":"another-conversation","cwd":work}) } else { its.clone() });
        let day_before = there.join("2026/12/22");
        readable(&day_before, case != "a folder there that can't be read");
        match case {
            "another of its name there" => drop(rollout(&there, 22, REPORTED, its)),
            "the same file there by another path" => std::fs::hard_link(&source, day_before.join(format!("rollout-2026-12-22T00-00-00-{REPORTED}.jsonl"))).unwrap(),
            _ => {}
        }
        let imported = import_codex(&eng, &work.to_string_lossy());
        readable(&day_before, true);
        let lineage = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((case, imported.error_code, lineage.conversation_id, crate::harness::collect_files_with_ext(&there, "jsonl").len()));
    }
    let (refused, kept) = (|| Some("import_failed".to_owned()), || Some(RECORDED.to_owned()));
    assert_eq!(
        outcomes,
        [
            ("another's header", refused(), kept(), 0),
            ("another of its name there", refused(), kept(), 1),
            ("a folder there that can't be read", refused(), kept(), 0),
            ("the same file there by another path", None, Some(REPORTED.to_owned()), 1),
        ]
    );
}

#[test]
fn harness_fix8_a_codex_turn_ended_in_the_record_its_run_wrote_last() {
    let mut outcomes = Vec::new();
    for unopened in ["one of a longer name", "a second of its name"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let header = |id: &str| serde_json::json!({"id":id,"cwd":work});
        let left = rollout(&sessions, 21, RECORDED, header(RECORDED));
        current(&eng, RECORDED);
        let started = start(&eng, "b-1");
        assert!(started.ok, "{started:?}");
        let (agent, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng).unwrap());
        // Its /new left one record for another, and it keeps both open. A newer file is open in nothing.
        let begun = rollout(&sessions, 22, REPORTED, header(REPORTED));
        let longer = format!("another-{RECORDED}");
        let newer = rollout(&sessions, 23, if unopened == "one of a longer name" { &longer } else { RECORDED }, header(if unopened == "one of a longer name" { &longer } else { RECORDED }));
        for (path, at) in [(&left, 1_000), (&begun, 2_000), (&newer, 3_000)] {
            std::fs::File::options().write(true).open(path).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(at)).unwrap();
        }
        let open = [&left, &begun].map(|path| std::fs::File::open(path).unwrap());
        let held = held_here(&eng, &agent);
        drop(open);
        eng.held_at_turn_end(&agent, &held, None, &run);
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((unopened, now.conversation_id, now.transcript_path == Some(begun.to_string_lossy().into_owned())));
    }
    let followed = || Some(REPORTED.to_owned());
    assert_eq!(outcomes, [("one of a longer name", followed(), true), ("a second of its name", followed(), true)]);
}

#[test]
fn harness_fix8_codexs_first_report_records_the_verified_record() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, sessions) = codex_agent(&eng, &dir);
    let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
    let backup = sessions.join(format!("backup-{REPORTED}.jsonl"));
    std::fs::write(&backup, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"another-conversation\",\"cwd\":\"/elsewhere\"}}\n").unwrap();
    assert!(start(&eng, "b-1").ok);
    hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":backup}));
    let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
    assert_eq!((now.conversation_id.as_deref(), now.transcript_path), (Some(REPORTED), Some(record.to_string_lossy().into_owned())));
}

/// Claude Code's reports of b-1's harness: a `/branch` of RECORDED into REPORTED, its two
/// halves, and another between them.
fn branch_begins() -> serde_json::Value {
    serde_json::json!({"hook_event_name":"SessionStart","source":"fork","session_id":REPORTED})
}
fn branch_leaves() -> serde_json::Value {
    serde_json::json!({"hook_event_name":"SessionEnd","session_id":RECORDED})
}
fn tool_ends() -> serde_json::Value {
    serde_json::json!({"hook_event_name":"PostToolUse","tool_name":"Read","session_id":RECORDED})
}

/// b-1 as its next start leaves it, its run over by itself: why that start asked, the
/// conversation recorded, and the one a person is asked about.
fn started_again(eng: &ArmadaEngine) -> (Option<String>, Option<String>, Option<String>) {
    let untold = eng.hold_end_tells();
    ends_by_itself(eng);
    let next = next_start(eng);
    drop(untold);
    next
}

/// [`started_again`], its run over already.
fn next_start(eng: &ArmadaEngine) -> (Option<String>, Option<String>, Option<String>) {
    let next = start(eng, "b-1");
    let lineage = eng.db.get_agent("site", "b-1").unwrap().lineage;
    (next.error_code, lineage.conversation_id, lineage.unsure.and_then(|unsure| unsure.reported))
}

/// What [`started_again`] says of a branch followed, and of one asked about.
fn followed() -> (Option<String>, Option<String>, Option<String>) {
    (None, Some(REPORTED.to_owned()), None)
}
fn asked_about() -> (Option<String>, Option<String>, Option<String>) {
    (Some("conversation_to_choose".to_owned()), Some(RECORDED.to_owned()), Some(REPORTED.to_owned()))
}

/// b-1, a Claude Code agent in RECORDED, REPORTED a branch of it in its folder.
fn with_a_branch(eng: &Arc<ArmadaEngine>, dir: &Path) -> PathBuf {
    let work = with_fake_claude(eng, dir, NAMED_CLAUDE, Default::default(), vec![]);
    claude_record(eng, &work, RECORDED);
    claude_branch_record(eng, &work);
    current(eng, RECORDED);
    work
}

#[test]
fn harness_fix8_a_fork_that_could_not_be_saved_is_settled_by_what_was_heard() {
    let mut outcomes = Vec::new();
    for case in ["its fork said again", "a tool's end between its halves", "its record another's copy since", "its record gone since"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_a_branch(&eng, &dir);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        eng.hold_clock();
        let say = |report| hooked(&eng, &caller, CliKind::Claude, report);
        let between = case == "a tool's end between its halves";
        say(if between { branch_begins() } else { branch_leaves() });
        refuse_saves(&eng);
        say(if between { tool_ends() } else { branch_begins() });
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), REPORTED);
        match case {
            "its record another's copy since" => {
                let copied = std::fs::read_to_string(&record).unwrap().replace(RECORDED, "another-conversation");
                std::fs::write(&record, copied).unwrap();
            }
            "its record gone since" => std::fs::remove_file(&record).unwrap(),
            _ => {}
        }
        allow_saves(eng.db.path());
        match case {
            "its fork said again" => say(branch_begins()),
            _ if between => say(branch_leaves()),
            _ => {}
        }
        outcomes.push((case, started_again(&eng)));
    }
    assert_eq!(
        outcomes,
        [("its fork said again", followed()), ("a tool's end between its halves", asked_about()), ("its record another's copy since", asked_about()), ("its record gone since", asked_about()),]
    );
}

#[test]
fn harness_fix8_a_first_report_that_could_not_be_taken_is_not_lost() {
    let mut outcomes = Vec::new();
    for case in ["another after it", "its run over, the agent not read", "its run over, its record not saved", "its run over, and a person chose afresh"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let report =
            |id: &str| serde_json::json!({"hook_event_name":"SessionStart","source":"startup","session_id":id,"transcript_path":rollout(&sessions, 23, id, serde_json::json!({"id":id,"cwd":work}))});
        eng.start_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.start_hold);
        let unsaved = case == "its run over, its record not saved";
        std::thread::scope(|scope| {
            let new = {
                let eng = &*eng;
                scope.spawn(move || {
                    if !unsaved {
                        crate::engine::follow::BEFORE_EARLY_TAKEN.with(|hook| *hook.borrow_mut() = Some(Box::new(|| crate::db::AGENT_READS_FAIL.set(1))));
                    }
                    start(eng, "b-1")
                })
            };
            assert!(eng.start_hold.reached(60));
            let caller = agent_caller(&eng, "site", "b-1");
            hooked(&eng, &caller, CliKind::Codex, report("first-report"));
            if case == "another after it" {
                hooked(&eng, &caller, CliKind::Codex, report(REPORTED));
            } else {
                ends_by_itself(&eng);
            }
            if unsaved {
                rusqlite::Connection::open(eng.db.path())
                    .unwrap()
                    .execute_batch("CREATE TRIGGER refuse_saves BEFORE UPDATE ON agents WHEN NEW.lineage_json LIKE '%first-report%' BEGIN SELECT RAISE(ABORT, 'failed save'); END;")
                    .unwrap();
            }
            drop(held);
            let started = new.join().unwrap();
            assert!(started.ok, "{started:?}");
        });
        allow_saves(eng.db.path());
        if case == "its run over, and a person chose afresh" {
            let chosen = choose(&eng, "b-1", None);
            assert!(chosen.ok, "{chosen:?}");
        }
        let recorded = || eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id;
        if case == "another after it" {
            turned_until(&eng, "a report is taken", &|| recorded().is_some());
        } else {
            let next = start(&eng, "b-1");
            assert!(next.ok, "{next:?}");
        }
        outcomes.push((case, recorded()));
    }
    let first = || Some("first-report".to_owned());
    assert_eq!(
        outcomes,
        [("another after it", first()), ("its run over, the agent not read", first()), ("its run over, its record not saved", first()), ("its run over, and a person chose afresh", None),]
    );
}

#[test]
fn harness_fix8_what_is_heard_before_a_start_saves_keeps_its_time_and_order() {
    let mut outcomes = Vec::new();
    for case in ["a branch's two halves", "its end 3 s after its fork", "a tool's end between them", "fork at the deadline", "fork delayed by load"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        with_a_branch(&eng, &dir);
        eng.start_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.start_hold);
        std::thread::scope(|scope| {
            let new = {
                let eng = &*eng;
                scope.spawn(move || start(eng, "b-1"))
            };
            assert!(eng.start_hold.reached(60));
            let caller = harness_of_run(&eng);
            eng.hold_clock();
            let end_first = matches!(case, "fork at the deadline" | "fork delayed by load");
            let (first, second) = if end_first { (branch_leaves(), branch_begins()) } else { (branch_begins(), branch_leaves()) };
            hooked(&eng, &caller, CliKind::Claude, first);
            match case {
                "its end 3 s after its fork" => eng.turn_clock(3_000),
                "a tool's end between them" => hooked(&eng, &caller, CliKind::Claude, tool_ends()),
                "fork at the deadline" => eng.turn_clock(2_000),
                "fork delayed by load" => eng.turn_clock(2_530),
                _ => {}
            }
            hooked(&eng, &caller, CliKind::Claude, second);
            drop(held);
            let started = new.join().unwrap();
            assert!(started.ok, "{started:?}");
        });
        outcomes.push((case, started_again(&eng)));
    }
    assert_eq!(
        outcomes,
        [
            ("a branch's two halves", followed()),
            ("its end 3 s after its fork", asked_about()),
            ("a tool's end between them", asked_about()),
            ("fork at the deadline", followed()),
            ("fork delayed by load", asked_about()),
        ]
    );
}

#[test]
fn harness_fix8_what_is_heard_as_a_fork_is_judged_keeps_its_time_and_order() {
    let mut outcomes = Vec::new();
    for case in ["its end", "its end 3 s after its fork", "a tool's end, then its end"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        with_a_branch(&eng, &dir);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        eng.hold_clock();
        let (judging, judged, go_on) = pause();
        std::thread::scope(|scope| {
            let fork = {
                let (eng, caller) = (&*eng, &caller);
                scope.spawn(move || {
                    crate::engine::follow::AFTER_FORK_JUDGED.with(|hook| *hook.borrow_mut() = Some(judging));
                    hooked(eng, caller, CliKind::Claude, branch_begins());
                })
            };
            judged.recv_timeout(REACHED_WITHIN).unwrap();
            match case {
                "its end 3 s after its fork" => eng.turn_clock(3_000),
                "a tool's end, then its end" => hooked(&eng, &caller, CliKind::Claude, tool_ends()),
                _ => {}
            }
            hooked(&eng, &caller, CliKind::Claude, branch_leaves());
            go_on.send(()).unwrap();
            fork.join().unwrap();
        });
        outcomes.push((case, started_again(&eng)));
    }
    assert_eq!(outcomes, [("its end", followed()), ("its end 3 s after its fork", asked_about()), ("a tool's end, then its end", asked_about())]);
}

#[test]
fn harness_fix8_a_clear_heard_as_the_one_before_is_followed_is_followed_too() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    let cleared = |id: &str| serde_json::json!({"hook_event_name":"SessionStart","source":"clear","session_id":id});
    eng.start_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.start_hold);
    let (taking, taken, take) = pause();
    let (probing, probed, go_on) = pause();
    std::thread::scope(|scope| {
        let new = {
            let eng = &*eng;
            scope.spawn(move || {
                crate::engine::follow::BEFORE_EARLY_TAKEN.with(|hook| *hook.borrow_mut() = Some(taking));
                start(eng, "b-1")
            })
        };
        assert!(eng.start_hold.reached(60));
        let caller = harness_of_run(&eng);
        hooked(&eng, &caller, CliKind::Claude, cleared("first-report"));
        drop(held);
        taken.recv_timeout(REACHED_WITHIN).unwrap();
        // The second comes before the first is followed, and whose it is is known only after.
        let second = {
            let (eng, report) = (&*eng, cleared(REPORTED));
            scope.spawn(move || {
                crate::engine::follow::AFTER_REPORT_PROBE.with(|hook| *hook.borrow_mut() = Some(probing));
                hooked(eng, &caller, CliKind::Claude, report);
            })
        };
        probed.recv_timeout(REACHED_WITHIN).unwrap();
        take.send(()).unwrap();
        let started = new.join().unwrap();
        assert!(started.ok, "{started:?}");
        go_on.send(()).unwrap();
        second.join().unwrap();
    });
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
}

#[test]
fn harness_fix8_a_look_tells_only_what_the_record_still_says() {
    let mut outcomes = Vec::new();
    for case in ["its hook recorded it since", "found since", "found since, and a person chose afresh"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let path = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
        assert!(start(&eng, "b-1").ok);
        let (seen, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng).unwrap());
        if case == "its hook recorded it since" {
            hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":path}));
        }
        eng.conversation_unsure(&seen, &run, "none made since it started");
        if case != "its hook recorded it since" {
            let found = eng.conversation_found(&seen, &run, REPORTED).unwrap().unwrap();
            ends_by_itself(&eng);
            if case == "found since, and a person chose afresh" {
                let chosen = choose(&eng, "b-1", None);
                assert!(chosen.ok, "{chosen:?}");
            }
            eng.conversation_recorded_now(&found, &run);
        }
        let told = |what: &str| events_of(&eng, EventKind::DaemonNotice).iter().filter(|event| event.payload[what] == true).count();
        outcomes.push((case, told("conversation_unsure"), told("conversation_recorded")));
    }
    assert_eq!(outcomes, [("its hook recorded it since", 0, 0), ("found since", 1, 1), ("found since, and a person chose afresh", 1, 0)]);
}

#[test]
fn harness_fix8_a_waiting_start_ends_in_the_save_that_takes_its_place() {
    let mut outcomes = Vec::new();
    for how in ["imported", "chosen"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        eng.hold_clock();
        let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        claude_record(&eng, &work, REPORTED);
        current(&eng, RECORDED);
        let caller = CallerContext::operator();
        let waiting = eng.start_after_shared_server(eng.db.get_agent("site", "b-1").unwrap(), Duration::from_secs(60), &caller, None, &eng.actor_of(&caller, None), None);
        assert!(waiting.is_ok(), "{waiting:?}");
        let ask = || if how == "imported" { import(&eng, "b-1", &work) } else { choose(&eng, "b-1", Some(REPORTED)) };
        refuse_saves(&eng);
        let unsaved = ask();
        allow_saves(eng.db.path());
        let now = eng.db.get_agent("site", "b-1").unwrap();
        let kept = now.state == AgentState::Starting && eng.view_of(&now).start_waits.is_some();
        // A save of its state apart from its conversation is refused from here on.
        rusqlite::Connection::open(eng.db.path())
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_saves BEFORE UPDATE ON agents WHEN NEW.state_json != OLD.state_json AND NEW.lineage_json = OLD.lineage_json BEGIN SELECT RAISE(ABORT, 'failed save'); END;",
            )
            .unwrap();
        let pushes = eng.subscribe_push();
        let done = ask();
        allow_saves(eng.db.path());
        let Some(ResponseData::Agent(view)) = done.data else { panic!("{done:?}") };
        let shown = pushes.try_iter().all(|push| !matches!(push, ServerPush::AgentUpdated(agent) if agent.handle == "b-1" && agent.state != AgentState::Stopped));
        outcomes.push((how, unsaved.error_code, kept, (view.state, view.start_waits.is_some()), shown, state_of(&eng)));
    }
    let stopped = |how| (how, Some("db_error".to_owned()), true, (AgentState::Stopped, false), true, AgentState::Stopped);
    assert_eq!(outcomes, [stopped("imported"), stopped("chosen")]);
}

#[test]
fn harness_fix8_a_stop_leaves_what_was_settled_beside_it() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    assert!(start(&eng, "b-1").ok);
    let at = Instant::now();
    hold_branch(&eng, at);
    // The stop can't mark the fork as the run ends. The fork's timer does, as the stop saves its state.
    rusqlite::Connection::open(eng.db.path())
        .unwrap()
        .execute_batch("CREATE TRIGGER refuse_saves BEFORE UPDATE ON agents WHEN NEW.lineage_json LIKE '%reported-conversation%' BEGIN SELECT RAISE(ABORT, 'failed save'); END;")
        .unwrap();
    let timer = Arc::clone(&eng);
    crate::engine::follow::BEFORE_STOP_SAVED.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            allow_saves(timer.db.path());
            timer.branch_settled(&("site".to_owned(), "b-1".to_owned()), Some(at), None).unwrap();
        }))
    });
    stop(&eng, "b-1");
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!((now.state, now.lineage.unsure.and_then(|unsure| unsure.reported).as_deref()), (AgentState::Stopped, Some(REPORTED)));
}

#[test]
fn harness_fix9_a_codex_record_that_does_not_say_whose_it_is_is_refused_everywhere() {
    let mut outcomes = Vec::new();
    for case in ["its first line cut short", "its first line a list", "its first line blank", "a first line that names no folder", "a link to it"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let record = rollout(&sessions, 23, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
        let whole = std::fs::read_to_string(&record).unwrap();
        match case {
            "its first line cut short" => std::fs::write(&record, &whole[..whole.len() / 2]).unwrap(),
            "its first line a list" => std::fs::write(&record, format!("[]\n{whole}")).unwrap(),
            "its first line blank" => std::fs::write(&record, format!("\n{whole}")).unwrap(),
            "a first line that names no folder" => drop(rollout(&sessions, 23, RECORDED, serde_json::json!({"id":RECORDED}))),
            _ => {
                let kept = dir.join("kept.jsonl");
                std::fs::rename(&record, &kept).unwrap();
                std::os::unix::fs::symlink(&kept, &record).unwrap();
            }
        }
        current(&eng, RECORDED);
        let offered = preview_to_claude(&eng).1.handover.unwrap().recorded.unwrap().readable;
        let chosen = choose(&eng, "b-1", Some(RECORDED)).ok;
        outcomes.push((case, offered, chosen, start(&eng, "b-1").error_code));
    }
    let refused = |case| (case, false, false, Some("not_its_conversation".to_owned()));
    assert_eq!(
        outcomes,
        [refused("its first line cut short"), refused("its first line a list"), refused("its first line blank"), refused("a first line that names no folder"), refused("a link to it"),]
    );
}

#[test]
fn harness_fix9_a_codex_turn_ended_in_the_file_its_run_wrote_last() {
    let mut outcomes = Vec::new();
    for case in ["an older file of its name open too", "another file put at its path before the look", "another file put at its path since"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let header = |id: &str| serde_json::json!({"id":id,"cwd":work});
        let written = |path: &Path, at: u64| std::fs::File::options().write(true).open(path).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(at)).unwrap();
        let left = rollout(&sessions, 21, RECORDED, header(RECORDED));
        current(&eng, RECORDED);
        let started = start(&eng, "b-1");
        assert!(started.ok, "{started:?}");
        let (agent, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng).unwrap());
        let older = rollout(&sessions, 20, REPORTED, header(REPORTED));
        let begun = rollout(&sessions, 22, REPORTED, header(REPORTED));
        written(&older, 1_000);
        written(&left, 2_000);
        written(&begun, 3_000);
        let replaced = case != "an older file of its name open too";
        let replace = || {
            let other = dir.join("other.jsonl");
            std::fs::copy(&begun, &other).unwrap();
            written(&other, 1_000);
            std::fs::rename(&other, &begun).unwrap();
        };
        let open: Vec<_> = [&older, &left, &begun].into_iter().skip(usize::from(replaced)).map(|path| std::fs::File::open(path).unwrap()).collect();
        if case == "another file put at its path before the look" {
            replace();
        }
        let held = held_here(&eng, &agent);
        if case == "another file put at its path since" {
            replace();
        }
        eng.held_at_turn_end(&agent, &held, None, &run);
        drop(open);
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((case, now.conversation_id, now.transcript_path == Some(begun.to_string_lossy().into_owned())));
    }
    // The file at its path now isn't the one its run wrote, and isn't recorded as its.
    let followed = |case, path| (case, Some(REPORTED.to_owned()), path);
    assert_eq!(
        outcomes,
        [followed("an older file of its name open too", true), followed("another file put at its path before the look", false), followed("another file put at its path since", false)]
    );
}

#[test]
fn harness_fix9_a_codex_import_publishes_only_a_record_its_next_start_resumes() {
    let mut outcomes = Vec::new();
    for case in ["begun in another folder than was said", "another record at its path as it is copied", "a link to it", "the same file there, begun in another folder"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, _) = codex_agent(&eng, &dir);
        current(&eng, RECORDED);
        let agent = eng.db.update_agent("site", "b-1", |agent| drop(agent.manifest.env.insert("CODEX_HOME".into(), dir.join("its-codex").to_string_lossy().into_owned()))).unwrap();
        let there = eng.store_of(&agent.manifest).codex_sessions();
        let from = eng.home_dir.join(".codex/sessions");
        let replaced = case == "another record at its path as it is copied";
        let begun_in = if replaced || case == "a link to it" { work.clone() } else { PathBuf::from("/work/a") };
        let source = rollout(&from, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":begun_in}));
        if replaced {
            let another = serde_json::json!({"id":"another-conversation","cwd":work});
            crate::harness::BEFORE_RECORD_COPIED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || drop(rollout(&from, 23, REPORTED, another)))));
        }
        if case == "a link to it" {
            let kept = dir.join("kept.jsonl");
            std::fs::rename(&source, &kept).unwrap();
            std::os::unix::fs::symlink(&kept, &source).unwrap();
        }
        if case == "the same file there, begun in another folder" {
            let day = there.join("2026/12/23");
            std::fs::create_dir_all(&day).unwrap();
            std::fs::hard_link(&source, day.join(source.file_name().unwrap())).unwrap();
        }
        let work = work.to_string_lossy();
        let imported = import_codex(&eng, if case == "begun in another folder than was said" { "/work/b" } else { &work });
        let lineage = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((case, imported.error_code, lineage.conversation_id, crate::harness::collect_files_with_ext(&there, "jsonl").len()));
    }
    let refused = |case, there| (case, Some("import_failed".to_owned()), Some(RECORDED.to_owned()), there);
    assert_eq!(
        outcomes,
        [
            refused("begun in another folder than was said", 0),
            refused("another record at its path as it is copied", 0),
            refused("a link to it", 0),
            refused("the same file there, begun in another folder", 1),
        ]
    );
}

#[test]
fn harness_fix9_an_import_from_another_home_keeps_the_folder_its_agent_works_in() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (_, sessions) = codex_agent(&eng, &dir);
    // (Its folder is in that home.)
    let home = dir.join("another-home");
    let work = home.join("src/site");
    std::fs::create_dir_all(&work).unwrap();
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cwd = work.to_string_lossy().into_owned()).unwrap();
    let source = rollout(&home.join(".codex/sessions"), 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
    let original = std::fs::read(&source).unwrap();
    refuse_saves(&eng);
    let failed = import_codex_from(&eng, &home, &work.to_string_lossy());
    allow_saves(eng.db.path());
    assert_eq!(failed.error_code.as_deref(), Some("db_error"));
    assert_eq!(std::fs::read(&source).unwrap(), original);
    assert!(crate::conversations::codex_rollouts_of(&sessions, REPORTED).unwrap().is_empty(), "the failed import left a copy that blocks the next attempt");
    let imported = import_codex_from(&eng, &home, &work.to_string_lossy());
    assert_eq!((imported.error_code, next_start(&eng)), (None, followed()));
}

#[test]
fn harness_fix9_reports_are_taken_in_the_order_they_came_whoever_is_known_first() {
    let mut outcomes = Vec::new();
    for case in ["a tool's end between a branch's halves", "the first of two /clears"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        with_a_branch(&eng, &dir);
        assert!(start(&eng, "b-1").ok);
        let caller = harness_caller(&eng);
        eng.hold_clock();
        let clears = |id: &str| serde_json::json!({"hook_event_name":"SessionStart","source":"clear","session_id":id});
        let (first, second) = if case == "the first of two /clears" {
            (clears("first-report"), clears(REPORTED))
        } else {
            hooked(&eng, &caller, CliKind::Claude, branch_begins());
            (tool_ends(), branch_leaves())
        };
        let (asking, asked, go_on) = pause();
        std::thread::scope(|scope| {
            let first = {
                let (eng, caller) = (&*eng, &caller);
                scope.spawn(move || {
                    crate::engine::follow::BEFORE_CALLER_KNOWN.with(|hook| *hook.borrow_mut() = Some(asking));
                    hooked(eng, caller, CliKind::Claude, first);
                })
            };
            asked.recv_timeout(REACHED_WITHIN).unwrap();
            hooked(&eng, &caller, CliKind::Claude, second);
            go_on.send(()).unwrap();
            first.join().unwrap();
        });
        outcomes.push((case, started_again(&eng)));
    }
    assert_eq!(outcomes, [("a tool's end between a branch's halves", asked_about()), ("the first of two /clears", followed())]);
}

#[test]
fn harness_fix9_codexs_first_report_waits_for_records_that_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let mut outcomes = Vec::new();
    for case in ["a folder of them", "its own", "a folder of them, and a person chose afresh"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
        let day_before = sessions.join("2026/12/22");
        let may_read = |may: bool| {
            if case == "its own" {
                std::fs::set_permissions(&record, std::fs::Permissions::from_mode(if may { 0o600 } else { 0 })).unwrap();
            } else {
                readable(&day_before, may);
            }
        };
        assert!(start(&eng, "b-1").ok);
        may_read(false);
        hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":record}));
        let unread = started_again(&eng).0;
        may_read(true);
        if case == "a folder of them, and a person chose afresh" {
            let chosen = choose(&eng, "b-1", None);
            assert!(chosen.ok, "{chosen:?}");
        }
        outcomes.push((case, unread, next_start(&eng)));
    }
    let unread = || Some("conversation_unread".to_owned());
    assert_eq!(outcomes, [("a folder of them", unread(), followed()), ("its own", unread(), followed()), ("a folder of them, and a person chose afresh", unread(), (None, None, None))]);
}

#[test]
fn harness_fix9_codexs_later_reports_try_the_first_again() {
    let mut outcomes = Vec::new();
    for later in ["UserPromptSubmit", "PostCompact"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
        assert!(start(&eng, "b-1").ok);
        let caller = agent_caller(&eng, "site", "b-1");
        let say = |event: &str| hooked(&eng, &caller, CliKind::Codex, serde_json::json!({"hook_event_name":event,"session_id":REPORTED,"transcript_path":record}));
        // Its one timer has gone by, and the record still can't be saved.
        eng.with_run(&("site".to_owned(), "b-1".to_owned()), |marks| marks.heard_again = true);
        refuse_saves(&eng);
        say("SessionStart");
        allow_saves(eng.db.path());
        say(later);
        outcomes.push((later, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id));
    }
    assert_eq!(outcomes, [("UserPromptSubmit", Some(REPORTED.to_owned())), ("PostCompact", Some(REPORTED.to_owned()))]);
}

#[test]
fn harness_fix9_a_report_its_run_left_unfinished_still_parts_a_branchs_halves() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    hooked(&eng, &caller, CliKind::Claude, branch_begins());
    let (probing, probed, go_on) = pause();
    let next = std::thread::scope(|scope| {
        let between = {
            let (eng, caller) = (&*eng, &caller);
            scope.spawn(move || {
                crate::engine::follow::AFTER_REPORT_PROBE.with(|hook| *hook.borrow_mut() = Some(probing));
                hooked(eng, caller, CliKind::Claude, tool_ends());
            })
        };
        probed.recv_timeout(REACHED_WITHIN).unwrap();
        hooked(&eng, &caller, CliKind::Claude, branch_leaves());
        let next = started_again(&eng);
        go_on.send(()).unwrap();
        between.join().unwrap();
        next
    });
    assert_eq!(next, asked_about());
}

#[test]
fn harness_fix9_a_report_from_a_process_not_known_parts_a_branchs_halves() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    hooked(&eng, &caller, CliKind::Claude, branch_begins());
    hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Claude, tool_ends());
    hooked(&eng, &caller, CliKind::Claude, branch_leaves());
    assert_eq!(started_again(&eng), asked_about());
}

#[test]
fn harness_fix9_a_fork_asked_about_is_not_followed_when_it_is_said_again() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    for report in [branch_begins(), tool_ends(), branch_begins(), branch_leaves()] {
        hooked(&eng, &caller, CliKind::Claude, report);
    }
    assert_eq!(started_again(&eng), asked_about());
}

#[test]
fn harness_fix9_a_start_that_cannot_be_saved_leaves_nothing_running() {
    let mut outcomes = Vec::new();
    for (case, shown, saved_as) in [("a start", "Ready", "starting"), ("a resume its harness refused", "Conversation not found", "resume_mismatch")] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, &format!("printf '{shown}\\n'; exec sleep 3600"), Default::default(), vec![]);
        claude_record(&eng, &work, RECORDED);
        current(&eng, RECORDED);
        eng.start_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.start_hold);
        let unsaved = std::thread::scope(|scope| {
            let new = {
                let eng = &*eng;
                scope.spawn(move || start(eng, "b-1"))
            };
            assert!(eng.start_hold.reached(60));
            // (The start reads its screen once: only what it is to see there is there by then,
            // and only the save that should come of it is refused.)
            until("its harness has said it", 30, &|| eng.ptys.get("site", "b-1").is_some_and(|session| session.plain_text(30).contains(shown)));
            let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
            sql.execute_batch(&format!(
                "CREATE TRIGGER refuse_saves BEFORE UPDATE ON agents WHEN json_extract(NEW.state_json, '$.kind') = '{saved_as}' BEGIN SELECT RAISE(ABORT, 'failed save'); END;"
            ))
            .unwrap();
            drop(held);
            new.join().unwrap().error_code
        });
        let running = eng.ptys.get("site", "b-1").is_some_and(|session| session.is_alive());
        allow_saves(eng.db.path());
        outcomes.push((case, unsaved, running, start(&eng, "b-1").error_code));
    }
    let undone = |case| (case, Some("db_error".to_owned()), false, None);
    assert_eq!(outcomes, [undone("a start"), undone("a resume its harness refused")]);
}

#[test]
fn harness_fix9_a_runs_end_leaves_a_branchs_other_half_its_turn() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    hooked(&eng, &caller, CliKind::Claude, branch_begins());
    let untold = eng.hold_end_tells();
    let (probing, probed, go_on) = pause();
    std::thread::scope(|scope| {
        let left = {
            let (eng, caller) = (&*eng, &caller);
            scope.spawn(move || {
                crate::engine::follow::AFTER_REPORT_PROBE.with(|hook| *hook.borrow_mut() = Some(probing));
                hooked(eng, caller, CliKind::Claude, branch_leaves());
            })
        };
        probed.recv_timeout(REACHED_WITHIN).unwrap();
        let ended = eng.ptys.get("site", "b-1").unwrap();
        ends_by_itself(&eng);
        eng.run_ended(&ended);
        go_on.send(()).unwrap();
        left.join().unwrap();
    });
    let next = next_start(&eng);
    drop(untold);
    assert_eq!(next, followed());
}

#[test]
fn harness_fix9_a_found_conversation_is_promised_only_where_its_next_start_resumes_it() {
    let mut outcomes = Vec::new();
    for road in ["found by the watch", "begun by its harness"] {
        for case in ["its one record", "a second of its name", "a folder that can't be listed"] {
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let (work, sessions) = codex_agent(&eng, &dir);
            let header = |id: &str| serde_json::json!({"id":id,"cwd":work});
            if road == "begun by its harness" {
                rollout(&sessions, 20, RECORDED, header(RECORDED));
                current(&eng, RECORDED);
            }
            let started = start(&eng, "b-1");
            assert!(started.ok, "{started:?}");
            let (seen, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng).unwrap());
            let record = rollout(&sessions, 23, REPORTED, header(REPORTED));
            if case == "a second of its name" {
                rollout(&sessions, 22, REPORTED, header(REPORTED));
            }
            let day_before = sessions.join("2026/12/21");
            readable(&day_before, case != "a folder that can't be listed");
            if road == "begun by its harness" {
                let _open = std::fs::File::open(&record).unwrap();
                let held = held_here(&eng, &seen);
                eng.held_at_turn_end(&seen, &held, None, &run);
            } else {
                eng.conversation_unsure(&seen, &run, "none made since it started");
                let found = eng.conversation_found(&seen, &run, REPORTED).unwrap().unwrap();
                eng.conversation_recorded_now(&found, &run);
            }
            let told: Vec<bool> = events_of(&eng, EventKind::DaemonNotice)
                .iter()
                .filter(|event| event.payload["conversation_recorded"] == true || event.payload["conversation_changed"] == true)
                .map(|event| ["it is resumed at its next start", "Its next start resumes it"].iter().any(|promise| event.summary.contains(promise)))
                .collect();
            let (refused, recorded, _) = started_again(&eng);
            readable(&day_before, true);
            assert_eq!(recorded.as_deref(), Some(REPORTED));
            outcomes.push((road, case, told, refused));
        }
    }
    let told = |road| {
        let refused = || Some("not_its_conversation".to_owned());
        [(road, "its one record", vec![true], None), (road, "a second of its name", vec![false], refused()), (road, "a folder that can't be listed", vec![false], refused())]
    };
    assert_eq!(outcomes, [told("found by the watch"), told("begun by its harness")].concat());
}

#[test]
fn harness_fix9_a_branch_that_could_not_be_saved_is_followed_before_the_next_begins() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_a_branch(&eng, &dir);
    let next = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), "second-branch");
    std::fs::write(next, format!("{}\n", serde_json::json!({"type":"user","message":{"role":"user","content":"Review"},"forkedFrom":{"sessionId":REPORTED}}))).unwrap();
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    let say = |report| hooked(&eng, &caller, CliKind::Claude, report);
    say(branch_leaves());
    refuse_saves(&eng);
    say(branch_begins());
    allow_saves(eng.db.path());
    say(serde_json::json!({"hook_event_name":"SessionEnd","session_id":REPORTED}));
    say(serde_json::json!({"hook_event_name":"SessionStart","source":"fork","session_id":"second-branch"}));
    assert_eq!(started_again(&eng), (None, Some("second-branch".to_owned()), None));
}

#[test]
fn harness_fix10_a_link_of_its_name_or_a_record_of_no_folder_is_refused() {
    let mut outcomes = Vec::new();
    for case in
        ["a link to nothing in its place", "a link to nothing beside it", "a link to it beside it", "a folder with no name", "a folder that isn't a whole path", "a folder with a NUL in its name"]
    {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let folder = match case {
            "a folder with no name" => PathBuf::new(),
            "a folder that isn't a whole path" => PathBuf::from("site"),
            "a folder with a NUL in its name" => PathBuf::from(format!("{}\0old", work.display())),
            _ => work,
        };
        let record = rollout(&sessions, 23, RECORDED, serde_json::json!({"id":RECORDED,"cwd":folder}));
        let beside = sessions.join(format!("2026/12/22/rollout-2026-12-22T00-00-00-{RECORDED}.jsonl"));
        std::fs::create_dir_all(beside.parent().unwrap()).unwrap();
        let nothing = dir.join("nothing.jsonl");
        match case {
            "a link to nothing in its place" => {
                std::fs::remove_file(&record).unwrap();
                std::os::unix::fs::symlink(&nothing, &record).unwrap();
            }
            "a link to nothing beside it" => std::os::unix::fs::symlink(&nothing, &beside).unwrap(),
            "a link to it beside it" => std::os::unix::fs::symlink(&record, &beside).unwrap(),
            _ => {}
        }
        current(&eng, RECORDED);
        let chosen = choose(&eng, "b-1", Some(RECORDED)).ok;
        let refused = start(&eng, "b-1").error_code;
        outcomes.push((case, chosen, refused, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id));
    }
    let refused = |case| (case, false, Some("not_its_conversation".to_owned()), Some(RECORDED.to_owned()));
    assert_eq!(
        outcomes,
        [
            refused("a link to nothing in its place"),
            refused("a link to nothing beside it"),
            refused("a link to it beside it"),
            refused("a folder with no name"),
            refused("a folder that isn't a whole path"),
            refused("a folder with a NUL in its name"),
        ]
    );
}

#[test]
fn harness_fix10_an_import_is_refused_where_its_next_start_would_not_read_it() {
    let mut outcomes = Vec::new();
    for case in ["a link to it where the agent looks", "a link to it beside it there", "a first line too long until it is rewritten"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, _) = codex_agent(&eng, &dir);
        current(&eng, RECORDED);
        let agent = eng.db.update_agent("site", "b-1", |agent| drop(agent.manifest.env.insert("CODEX_HOME".into(), dir.join("its-codex").to_string_lossy().into_owned()))).unwrap();
        let there = eng.store_of(&agent.manifest).codex_sessions();
        let from = eng.home_dir.join(".codex/sessions");
        let source_cwd = if case != "a first line too long until it is rewritten" {
            let source = rollout(&from, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
            let named = |day: u32| there.join(format!("rollout-2026-12-{day}T00-00-00-{REPORTED}.jsonl"));
            std::fs::create_dir_all(&there).unwrap();
            std::os::unix::fs::symlink(&source, named(22)).unwrap();
            if case == "a link to it beside it there" {
                std::fs::hard_link(&source, named(23)).unwrap();
            }
            work.to_string_lossy().into_owned()
        } else {
            let long = format!("/{}", "long".repeat(4 * work.as_os_str().len()));
            let times = crate::conversations::RECORD_BYTES / long.len() + 1;
            rollout(&from, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":long,"seen":vec![long.as_str(); times]}));
            long
        };
        let imported = operator(
            &eng,
            Request::SessionImport {
                tree_id: "site".into(),
                handle: "b-1".into(),
                cli: CliKind::Codex,
                source_home: eng.home_dir.to_string_lossy().into_owned(),
                conversation_id: REPORTED.into(),
                source_cwd,
                target_cwd: Some(work.to_string_lossy().into_owned()),
            },
        );
        outcomes.push((case, imported.error_code, eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id));
    }
    let refused = |case| (case, Some("import_failed".to_owned()), Some(RECORDED.to_owned()));
    assert_eq!(outcomes, [refused("a link to it where the agent looks"), refused("a link to it beside it there"), refused("a first line too long until it is rewritten")]);
}

#[test]
fn harness_fix10_an_import_moves_each_path_once_and_no_other() {
    let dir = short_test_dir("import-paths");
    let whole = |path: &str| dir.join(path).to_string_lossy().into_owned();
    let mut outcomes = Vec::new();
    // The agent works in the folder that holds both homes; and in one whose name begins another's.
    for (from, to) in [("", ""), ("sam/src", "kim/work"), ("sam/source", r#"kim/weekly "notes"\archive"#)] {
        let (from, to) = if from.is_empty() { (dir.to_string_lossy().into_owned(), dir.to_string_lossy().into_owned()) } else { (whole(from), whole(to)) };
        let source = crate::harness::claude_transcript(&dir.join("sam"), &from, REPORTED);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let told = |from: &str, home: &str| format!("In {from} see {home}/notes, {home}/src-old/notes and {}.", whole("samuel/notes"));
        let paths = serde_json::json!([from, whole("sam/notes"), whole("sam/src-old/notes"), whole("samuel/notes"), told(&from, &whole("sam"))]);
        std::fs::write(&source, format!("{paths}\n")).unwrap();
        let store = crate::conversations::Store::of(&dir.join("kim"), &to, &Default::default(), &dir.join("reads"));
        let imported = crate::harness::import_session(CliKind::Claude, &dir.join("sam"), &store, REPORTED, &from, &to).unwrap();
        let paths: Vec<String> = serde_json::from_str(&std::fs::read_to_string(imported.transcript_path).unwrap()).unwrap();
        outcomes.push(paths);
    }
    let moved = |to: String| {
        let told = format!("In {to} see {0}/notes, {0}/src-old/notes and {1}.", whole("kim"), whole("samuel/notes"));
        vec![to, whole("kim/notes"), whole("kim/src-old/notes"), whole("samuel/notes"), told]
    };
    assert_eq!(outcomes, [moved(dir.to_string_lossy().into_owned()), moved(whole("kim/work")), moved(whole(r#"kim/weekly "notes"\archive"#))]);
}

#[test]
fn harness_fix10_a_report_that_names_nothing_or_no_one_parts_a_branchs_halves() {
    let mut outcomes = Vec::new();
    let cases = ["a start that names no conversation", "an end that names none", "a resume said by a process not known", "a fork into the one recorded said by one"];
    for case in cases {
        for (first, then) in [(branch_leaves(), branch_begins()), (branch_begins(), branch_leaves())] {
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            with_a_branch(&eng, &dir);
            assert!(start(&eng, "b-1").ok);
            let caller = harness_caller(&eng);
            eng.hold_clock();
            hooked(&eng, &caller, CliKind::Claude, first);
            match case {
                "a start that names no conversation" => hooked(&eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"resume"})),
                "an end that names none" => hooked(&eng, &caller, CliKind::Claude, serde_json::json!({"hook_event_name":"SessionEnd","session_id":"../elsewhere"})),
                _ => {
                    let source = if case == "a resume said by a process not known" { "resume" } else { "fork" };
                    hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":source,"session_id":RECORDED}));
                }
            }
            hooked(&eng, &caller, CliKind::Claude, then);
            outcomes.push((case, started_again(&eng)));
        }
    }
    let asked = |case| [(case, asked_about()), (case, asked_about())];
    assert_eq!(outcomes, cases.map(asked).concat());
}

#[test]
fn harness_fix10_a_report_of_the_last_run_settles_nothing_of_the_next() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    hooked(&eng, &caller, CliKind::Claude, branch_leaves());
    let (taking, taken, take) = pause();
    let (probing, probed, know) = pause();
    std::thread::scope(|scope| {
        // The last run's second report, being dealt with as that run ends.
        let last = {
            let (eng, caller) = (&*eng, &caller);
            scope.spawn(move || {
                crate::engine::follow::BEFORE_EARLY_TAKEN.with(|hook| *hook.borrow_mut() = Some(taking));
                hooked(eng, caller, CliKind::Claude, tool_ends());
            })
        };
        taken.recv_timeout(REACHED_WITHIN).unwrap();
        assert_eq!(started_again(&eng), (None, Some(RECORDED.to_owned()), None));
        // The next run's second is waiting: whose it is is looked for.
        let caller = harness_caller(&eng);
        hooked(&eng, &caller, CliKind::Claude, branch_begins());
        let second = {
            let eng = &*eng;
            scope.spawn(move || {
                crate::engine::follow::AFTER_REPORT_PROBE.with(|hook| *hook.borrow_mut() = Some(probing));
                hooked(eng, &caller, CliKind::Claude, branch_leaves());
            })
        };
        probed.recv_timeout(REACHED_WITHIN).unwrap();
        take.send(()).unwrap();
        last.join().unwrap();
        know.send(()).unwrap();
        second.join().unwrap();
    });
    assert_eq!(started_again(&eng), followed());
}

#[test]
fn harness_fix10_a_fork_said_again_leaves_the_next_one_held() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_a_branch(&eng, &dir);
    let next = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), "second-branch");
    std::fs::write(next, format!("{}\n", serde_json::json!({"type":"user","message":{"role":"user","content":"Review"},"forkedFrom":{"sessionId":REPORTED}}))).unwrap();
    assert!(start(&eng, "b-1").ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    let second = serde_json::json!({"hook_event_name":"SessionStart","source":"fork","session_id":"second-branch"});
    for report in [branch_leaves(), branch_begins(), second, branch_begins(), serde_json::json!({"hook_event_name":"SessionEnd","session_id":REPORTED})] {
        hooked(&eng, &caller, CliKind::Claude, report);
    }
    assert_eq!(started_again(&eng), (None, Some("second-branch".to_owned()), None));
}

#[test]
fn harness_fix10_a_descriptor_used_again_is_taken_for_what_it_is_now() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let mut outcomes = Vec::new();
    for case in ["another file", "a pipe that nothing writes to"] {
        let (eng, dir) = test_engine();
        let (work, sessions) = codex_agent(&eng, &dir);
        let record = rollout(&sessions, 23, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
        let put = dir.join("put-there");
        if case == "another file" {
            std::fs::copy(&record, &put).unwrap();
        } else {
            let name = std::ffi::CString::new(put.to_str().unwrap()).unwrap();
            // SAFETY: the name is a string of ours, ended by a nul.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        }
        let quietly = |write: bool| std::fs::File::options().read(true).write(write).custom_flags(libc::O_NONBLOCK).open(&put).unwrap();
        let (open, other) = (std::fs::File::open(&record).unwrap(), quietly(false));
        let (number, other_number) = (open.as_raw_fd(), other.as_raw_fd());
        let manifest = eng.db.get_agent("site", "b-1").unwrap().manifest;
        let store = eng.store_of(&manifest);
        let (say, said) = std::sync::mpsc::channel();
        let looking = std::thread::spawn(move || {
            crate::conversations::BEFORE_HELD_OPENED.with(|hook| {
                // SAFETY: both numbers are of files this test keeps open until the look is over.
                *hook.borrow_mut() = Some(Box::new(move || assert_eq!(unsafe { libc::dup2(other_number, number) }, number)));
            });
            say.send(crate::conversations::held_now(CliKind::Codex, &store, &manifest.cwd, &[std::process::id()], None)).unwrap();
        });
        let held = said.recv_timeout(REACHED_WITHIN).map(|held| held.unwrap().len());
        // (A look that waits for a writer is let go.)
        drop(quietly(true));
        looking.join().unwrap();
        drop((open, other));
        outcomes.push((case, held));
    }
    assert_eq!(outcomes, [("another file", Ok(0)), ("a pipe that nothing writes to", Ok(0))]);
}

/// A Codex that draws what the test shows, started in the conversation recorded and at its
/// prompt: the folder it works in, and its rollout.
fn codex_at_its_prompt(eng: &Arc<ArmadaEngine>, dir: &Path) -> (PathBuf, PathBuf) {
    let work = with_fake_claude(eng, dir, &draws_and_holds(), Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
    let agent = eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Codex).unwrap();
    let record = rollout(&eng.store_of(&agent.manifest).codex_sessions(), 22, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
    current(eng, RECORDED);
    show(&work, 0, CODEX_AT_REST);
    let started = start(eng, "b-1");
    assert!(started.ok, "{started:?}");
    until("its prompt is seen", 30, &|| state_of(eng) == AgentState::Idle);
    (work, record)
}

/// Two turns of the agent's Codex begun and ended by its screen: what a turn's end finds of a
/// conversation it follows is saved at the next one's.
fn two_turns(eng: &ArmadaEngine, work: &Path) {
    for turn in [1, 3] {
        show(work, turn, CODEX_WORKING);
        until("its turn is under way", 30, &|| state_of(eng) == AgentState::Working);
        show(work, turn + 1, CODEX_AT_REST);
        until("the turn's end is saved", 30, &|| state_of(eng) == AgentState::Idle);
    }
}

/// The agent's Codex in the middle of a turn its rollout tells of, a link put in that rollout's
/// place, and `told` of another turn in the file the link leads to. `name`: the rollout's, where
/// it has another than Codex's.
fn told_through_a_link(eng: &Arc<ArmadaEngine>, dir: &Path, name: Option<&str>, told: &[serde_json::Value]) -> PathBuf {
    let (work, mut record) = codex_at_its_prompt(eng, dir);
    if let Some(name) = name {
        let named = record.with_file_name(name);
        std::fs::rename(&record, &named).unwrap();
        record = named;
        eng.db.update_agent("site", "b-1", |agent| agent.lineage.transcript_path = record.to_str().map(str::to_owned)).unwrap();
        // (A turn there already as a rollout is first read is an earlier run's.)
        let reader = || eng.with_run(&("site".to_owned(), "b-1".to_owned()), |marks| marks.turn_record.clone());
        until("its rollout is read under that name", 30, &|| reader().is_some_and(|(path, reader)| path == record && reader.lock().unwrap().question_read_complete()));
    }
    let tell = |file: &Path, told: &[serde_json::Value]| {
        let told: String = told.iter().map(|payload| format!("{}\n", serde_json::json!({"type":"event_msg","payload":payload}))).collect();
        std::io::Write::write_all(&mut std::fs::File::options().append(true).open(file).unwrap(), told.as_bytes()).unwrap();
    };
    tell(&record, &[serde_json::json!({"type":"task_started","turn_id":"its-own"})]);
    until("its rollout's turn is seen under way", 30, &|| state_of(eng) == AgentState::Working);
    // (Its screen too: with no rollout to read, the watch goes by that.)
    show(&work, 1, CODEX_WORKING);
    until("its screen shows it at work", 30, &|| eng.ptys.get("site", "b-1").unwrap().active_screen_text().contains("esc to interrupt"));
    let other = dir.join("other.jsonl");
    std::fs::rename(&record, &other).unwrap();
    std::os::unix::fs::symlink(&other, &record).unwrap();
    tell(&other, told);
    work
}

#[test]
fn harness_fix10_a_turn_begun_through_a_link_is_not_the_agents() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = told_through_a_link(&eng, &dir, None, &[serde_json::json!({"type":"task_started","turn_id":"elsewhere"})]);
    show(&work, 2, CODEX_AT_REST);
    until("it is at its prompt again", 30, &|| state_of(&eng) == AgentState::Idle);
    // (Its own, whose end no one will read, keeps no restart waiting either.)
    assert!(!eng.restart_must_defer(&eng.db.get_agent("site", "b-1").unwrap()));
}

#[test]
fn harness_fix10_words_told_through_a_link_are_not_the_agents() {
    let mut outcomes = Vec::new();
    // (The daemon once recorded rollouts under names Codex never gives.)
    let older = format!("saved-{RECORDED}.jsonl");
    for name in [None, Some(older.as_str())] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let ended = serde_json::json!({"type":"task_complete","turn_id":"elsewhere","last_agent_message":"Words of another file."});
        let work = told_through_a_link(&eng, &dir, name, &[serde_json::json!({"type":"task_started","turn_id":"elsewhere"}), ended]);
        std::fs::write(work.join("end"), "").unwrap();
        until("its run has ended", 30, &|| matches!(state_of(&eng), AgentState::Exited { .. }));
        outcomes.push((name, eng.db.get_agent("site", "b-1").unwrap().last_message));
    }
    assert_eq!(outcomes, [(None, None), (Some(older.as_str()), None)]);
}

#[test]
fn harness_fix10_the_watch_reads_nothing_put_in_a_records_place() {
    let mut outcomes = Vec::new();
    for case in ["in the place of one its /new began", "in the place of the one it resumed", "nothing, once it was removed", "a link, and its run holds none"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, mut record) = codex_at_its_prompt(&eng, &dir);
        if case == "in the place of one its /new began" {
            // Finish the resumed turn before /new. A different ID on
            // that first turn would correctly stop here at ResumeMismatch.
            tell(&record, &a_turn("resumed", "Initial answer."));
            until("the resumed turn ends before /new", 30, &|| words_told(&eng) == ["Initial answer."]);
            record = rollout(&eng.store_of(&eng.db.get_agent("site", "b-1").unwrap().manifest).codex_sessions(), 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
        }
        // The same words, and a model its run never named.
        let other = dir.join("other.jsonl");
        std::fs::copy(&record, &other).unwrap();
        let model = serde_json::json!({"type":"turn_context","payload":{"model":"another-model"}});
        std::io::Write::write_all(&mut std::fs::File::options().append(true).open(&other).unwrap(), format!("{model}\n").as_bytes()).unwrap();
        if case == "a link, and its run holds none" {
            std::fs::remove_file(&record).unwrap();
            std::os::unix::fs::symlink(&other, &record).unwrap();
        } else {
            holds(&work, &record);
            if case == "nothing, once it was removed" { std::fs::remove_file(&record) } else { std::fs::rename(&other, &record) }.unwrap();
        }
        two_turns(&eng, &work);
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((case, now.conversation_id, now.transcript_path.is_some(), now.started_with.and_then(|with| with.reported_model)));
    }
    let unread = |case, id: &str| (case, Some(id.to_owned()), false, None);
    assert_eq!(
        outcomes,
        [
            unread("in the place of one its /new began", REPORTED),
            unread("in the place of the one it resumed", RECORDED),
            unread("nothing, once it was removed", RECORDED),
            unread("a link, and its run holds none", RECORDED)
        ]
    );
}

#[test]
fn harness_fix10_a_record_is_named_only_while_the_file_read_is_there() {
    let mut outcomes = Vec::new();
    for road in ["its first report", "its turn's end", "found as it was looked for"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let replaces = |record: &Path| {
            let (record, other) = (record.to_path_buf(), dir.join("other.jsonl"));
            move || {
                std::fs::write(&other, "{}\n").unwrap();
                std::fs::rename(&other, &record).unwrap();
            }
        };
        if road == "found as it was looked for" {
            let held = Release(&eng.found_hold);
            found_and_held(&eng, &dir, CliKind::Codex);
            let sessions = eng.store_of(&eng.db.get_agent("site", "b-1").unwrap().manifest).codex_sessions();
            replaces(&sessions.join(format!("2026/12/23/rollout-2026-12-23T00-00-00-{REPORTED}.jsonl")))();
            looked(&eng, held);
            let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
            outcomes.push((road, now.conversation_id, now.transcript_path));
            continue;
        }
        let (work, sessions) = codex_agent(&eng, &dir);
        let header = |id: &str| serde_json::json!({"id":id,"cwd":work});
        if road == "its turn's end" {
            rollout(&sessions, 20, RECORDED, header(RECORDED));
            current(&eng, RECORDED);
        }
        let started = start(&eng, "b-1");
        assert!(started.ok, "{started:?}");
        let (seen, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng).unwrap());
        let record = rollout(&sessions, 23, REPORTED, header(REPORTED));
        let replace: Box<dyn FnOnce()> = Box::new(replaces(&record));
        if road == "its first report" {
            crate::engine::hooks::AFTER_CODEX_ROLLOUT_LOOKUP.with(|hook| *hook.borrow_mut() = Some(replace));
            hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":record}));
        } else {
            let _open = std::fs::File::open(&record).unwrap();
            let held = held_here(&eng, &seen);
            crate::engine::follow::AFTER_FOLLOW_PROBE.with(|hook| *hook.borrow_mut() = Some(replace));
            eng.held_at_turn_end(&seen, &held, None, &run);
        }
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((road, now.conversation_id, now.transcript_path));
    }
    let unnamed = |road| (road, Some(REPORTED.to_owned()), None);
    assert_eq!(outcomes, [unnamed("its first report"), unnamed("its turn's end"), unnamed("found as it was looked for")]);
}

#[test]
fn harness_fix10_what_is_said_of_the_next_start_is_what_it_does() {
    let mut outcomes = Vec::new();
    for case in ["another folder's record in its place", "no record left", "none, and its account is managed", "removed as it is recorded"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        rollout(&sessions, 20, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
        current(&eng, RECORDED);
        let started = start(&eng, "b-1");
        assert!(started.ok, "{started:?}");
        let (seen, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng).unwrap());
        let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
        let _open = std::fs::File::open(&record).unwrap();
        if case == "removed as it is recorded" {
            crate::engine::follow::BEFORE_FOLLOW_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || std::fs::remove_file(&record).unwrap())));
        } else {
            std::fs::remove_file(&record).unwrap();
        }
        if case == "another folder's record in its place" {
            rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":"/work/elsewhere"}));
        }
        let held = held_here(&eng, &seen);
        if case == "none, and its account is managed" {
            let managed = olo_armada_proto::AccountHold { programs: vec![CliKind::Codex], reason: olo_armada_proto::AccountReason::Managed, repair: None };
            eng.ownership.current.lock().unwrap().push(managed);
        }
        eng.held_at_turn_end(&seen, &held, None, &run);
        let told = events_of(&eng, EventKind::DaemonNotice).into_iter().find(|event| event.payload["conversation_changed"] == true).unwrap().summary;
        let says = ["resumes it", "would be refused", "starts afresh", "can’t resume it", "in the managed folder"].into_iter().filter(|says| told.contains(says)).collect::<Vec<_>>();
        // (A managed start needs the pool, which this has none of.)
        let next = (case != "none, and its account is managed").then(|| {
            let (refused, recorded, _) = started_again(&eng);
            (refused, recorded, events_of(&eng, EventKind::ResumeMismatch).iter().any(|event| event.payload["expected"] == REPORTED))
        });
        outcomes.push((case, says, next));
    }
    assert_eq!(
        outcomes,
        [
            ("another folder's record in its place", vec!["starts afresh"], Some((None, None, false))),
            ("no record left", vec!["can’t resume it"], Some((None, Some(REPORTED.to_owned()), true))),
            ("none, and its account is managed", vec!["would be refused", "in the managed folder"], None),
            ("removed as it is recorded", vec!["can’t resume it"], Some((None, Some(REPORTED.to_owned()), true))),
        ]
    );
}

#[test]
fn harness_fix11_a_turns_end_names_its_own_record_and_no_other() {
    use std::os::unix::ffi::OsStringExt;
    let mut outcomes = Vec::new();
    for case in ["another folder's at its path, its own moved away", "one that can't be opened now", "its own, in a folder whose name isn't text", "that one removed, and another of its name"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, record) = codex_at_its_prompt(&eng, &dir);
        let runs_on = |record: &Path, model: &str| {
            let model = serde_json::json!({"type":"turn_context","payload":{"model":model}});
            std::io::Write::write_all(&mut std::fs::File::options().append(true).open(record).unwrap(), format!("{model}\n").as_bytes()).unwrap();
        };
        match case {
            "another folder's at its path, its own moved away" => {
                holds(&work, &record);
                std::fs::rename(&record, dir.join("kept.jsonl")).unwrap();
                let sessions = record.ancestors().nth(4).unwrap();
                runs_on(&rollout(sessions, 22, RECORDED, serde_json::json!({"id":RECORDED,"cwd":"/work/elsewhere"})), "another-model");
            }
            "one that can't be opened now" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            _ => {
                let folder = record.ancestors().nth(2).unwrap().join(std::ffi::OsString::from_vec(b"\xff".to_vec()));
                let its = folder.join(record.file_name().unwrap());
                std::fs::create_dir(&folder).unwrap();
                std::fs::copy(&record, &its).unwrap();
                runs_on(&its, "its-model");
                holds(&work, &its);
                if case == "that one removed, and another of its name" {
                    std::fs::remove_file(&its).unwrap();
                    runs_on(&record, "another-model");
                } else {
                    std::fs::remove_file(&record).unwrap();
                }
            }
        }
        two_turns(&eng, &work);
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((case, now.transcript_path.map(|path| path == record.to_string_lossy()), now.started_with.and_then(|with| with.reported_model)));
    }
    assert_eq!(
        outcomes,
        [
            ("another folder's at its path, its own moved away", None, None),
            ("one that can't be opened now", Some(true), None),
            // (No text names it, and one near it names another file.)
            ("its own, in a folder whose name isn't text", None, Some("its-model".to_owned())),
            ("that one removed, and another of its name", None, None),
        ]
    );
}

#[test]
fn harness_fix11_a_start_and_an_import_go_on_where_a_folders_name_is_not_text() {
    use std::os::unix::ffi::OsStringExt;
    let mut outcomes = Vec::new();
    for road in ["a start that forgets another folder's", "an import"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let (id, cwd) = if road == "an import" { (REPORTED, work.clone()) } else { (RECORDED, PathBuf::from("/work/elsewhere")) };
        let named = rollout(&sessions, 23, id, serde_json::json!({"id":id,"cwd":cwd}));
        let folder = named.parent().unwrap();
        std::fs::rename(folder, folder.with_file_name(std::ffi::OsString::from_vec(b"\xff".to_vec()))).unwrap();
        current(&eng, RECORDED);
        if road == "an import" {
            // (Into another home of Codex's, its rollout under the same folders there.)
            eng.db.update_agent("site", "b-1", |agent| drop(agent.manifest.env.insert("CODEX_HOME".into(), dir.join("its-codex").to_string_lossy().into_owned()))).unwrap();
        }
        let asked = std::thread::scope(|scope| {
            let request = if road == "an import" {
                Request::SessionImport {
                    tree_id: "site".into(),
                    handle: "b-1".into(),
                    cli: CliKind::Codex,
                    source_home: eng.home_dir.to_string_lossy().into_owned(),
                    conversation_id: REPORTED.into(),
                    source_cwd: work.to_string_lossy().into_owned(),
                    target_cwd: Some(work.to_string_lossy().into_owned()),
                }
            } else {
                Request::AgentStart { tree_id: "site".into(), handle: "b-1".into() }
            };
            let eng = &*eng;
            scope.spawn(move || operator(eng, request)).join().map(|reply| reply.error_code)
        });
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        outcomes.push((road, asked.map_err(|_| "it panicked"), now.conversation_id, now.transcript_path));
    }
    assert_eq!(outcomes, [("a start that forgets another folder's", Ok(None), None, None), ("an import", Ok(None), Some(REPORTED.to_owned()), None)]);
}

#[test]
fn harness_fix11_a_rollout_replaced_as_its_turns_end_is_saved_is_named_no_more() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, record) = codex_at_its_prompt(&eng, &dir);
    show(&work, 1, CODEX_WORKING);
    until("its turn is under way", 30, &|| state_of(&eng) == AgentState::Working);
    eng.record_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.record_hold);
    show(&work, 2, CODEX_AT_REST);
    assert!(eng.record_hold.reached(60));
    put_another(&record);
    looked(&eng, held);
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!((now.state, now.lineage.conversation_id.as_deref(), now.lineage.transcript_path), (AgentState::Idle, Some(RECORDED), None));
}

#[test]
fn harness_fix11_a_look_puts_back_no_path_taken_out_as_it_looked() {
    let (eng, dir) = test_engine();
    codex_agent(&eng, &dir);
    current(&eng, RECORDED);
    let named = |path: Option<&str>| eng.db.update_agent("site", "b-1", |agent| agent.lineage.transcript_path = path.map(str::to_owned)).unwrap();
    let mut look = named(Some("/work/gone.jsonl"));
    let mut read = crate::engine::LookRead::of(&look);
    named(None);
    look.last_message = Some("Sorted the pears.".into());
    eng.save_look(look, &mut read).unwrap();
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!((now.last_message.as_deref(), now.lineage.transcript_path), (Some("Sorted the pears."), None));
}

#[test]
fn harness_fix11_a_start_names_its_rollout_only_while_it_is_there() {
    let mut outcomes = Vec::new();
    for case in ["removed while it was stopped", "replaced as its harness starts", "its own, under an older name"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let mut record = rollout(&sessions, 20, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
        if case == "its own, under an older name" {
            let older = record.with_file_name(format!("saved-{RECORDED}.jsonl"));
            std::fs::rename(&record, &older).unwrap();
            record = older;
        }
        current(&eng, RECORDED);
        eng.db.update_agent("site", "b-1", |agent| agent.lineage.transcript_path = record.to_str().map(str::to_owned)).unwrap();
        if case == "removed while it was stopped" {
            std::fs::remove_file(&record).unwrap();
        }
        eng.start_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.start_hold);
        let started = std::thread::scope(|scope| {
            let new = {
                let eng = &*eng;
                scope.spawn(move || start(eng, "b-1"))
            };
            assert!(eng.start_hold.reached(60));
            if case == "replaced as its harness starts" {
                put_another(&record);
            }
            drop(held);
            new.join().unwrap()
        });
        assert!(started.ok, "{started:?}");
        let now = eng.db.get_agent("site", "b-1").unwrap();
        // (By what was told: the watch's next look puts what its screen shows in the state's place.)
        outcomes.push((case, !events_of(&eng, EventKind::ResumeMismatch).is_empty(), now.lineage.transcript_path.is_some()));
    }
    assert_eq!(outcomes, [("removed while it was stopped", true, false), ("replaced as its harness starts", false, false), ("its own, under an older name", true, true)]);
}

#[test]
fn harness_fix11_a_rollout_read_is_kept_open_till_it_is_named() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, sessions) = codex_agent(&eng, &dir);
    let started = start(&eng, "b-1");
    assert!(started.ok, "{started:?}");
    let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
    // (While it is, no file made after it has its device and inode, and none can pass for it.)
    let gone = PathBuf::from(format!("{} (deleted)", record.display()));
    let open = move || std::fs::read_dir("/proc/self/fd").unwrap().flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to == gone));
    let (say, said) = std::sync::mpsc::channel();
    let (removed, look) = (record.clone(), open.clone());
    crate::engine::hooks::AFTER_CODEX_ROLLOUT_LOOKUP.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            std::fs::remove_file(&removed).unwrap();
            say.send(look()).unwrap();
        }));
    });
    hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":record}));
    assert_eq!((said.try_recv(), open()), (Ok(true), false));
}

#[test]
fn harness_fix11_other_agents_do_not_wait_for_the_disk_a_rollout_is_on() {
    let mut outcomes = Vec::new();
    for road in ["its first report", "its turn's end", "found as it was looked for"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        if road == "its turn's end" {
            rollout(&sessions, 20, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
            current(&eng, RECORDED);
        }
        let started = start(&eng, "b-1");
        assert!(started.ok, "{started:?}");
        let (seen, run) = (eng.db.get_agent("site", "b-1").unwrap(), run_of(&eng).unwrap());
        let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
        let open = std::fs::File::open(&record).unwrap();
        let held = held_here(&eng, &seen);
        drop(open);
        // The disk answers once another agent's record was saved, and its start admitted.
        let (say, answered) = std::sync::mpsc::channel();
        let another = eng.clone();
        crate::conversations::AT_RECORD_LOOKED_FOR.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let (eng, (done, over)) = (another.clone(), std::sync::mpsc::channel());
                std::thread::spawn(move || {
                    eng.db.update_agent("site", "b-1", |_| {}).unwrap();
                    drop(eng.lock_conversation_starts());
                    let _ = done.send(());
                });
                say.send(over.recv_timeout(REACHED_WITHIN).is_ok()).unwrap();
            }));
        });
        match road {
            "its first report" => {
                hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":record}));
            }
            "its turn's end" => drop(eng.held_at_turn_end(&seen, &held, None, &run)),
            _ => drop(eng.conversation_found(&seen, &run, REPORTED).unwrap()),
        }
        crate::conversations::AT_RECORD_LOOKED_FOR.with(|hook| *hook.borrow_mut() = None);
        let now = eng.db.get_agent("site", "b-1").unwrap().lineage;
        let mut answered: Vec<bool> = answered.try_iter().collect();
        answered.dedup();
        outcomes.push((road, now.conversation_id, now.transcript_path == record.to_str().map(str::to_owned), answered));
    }
    let named = |road| (road, Some(REPORTED.to_owned()), true, vec![true]);
    assert_eq!(outcomes, [named("its first report"), named("its turn's end"), named("found as it was looked for")]);
}

#[test]
fn harness_fix11_an_import_moves_a_folder_and_no_longer_or_other_path() {
    let dir = short_test_dir("import-folders");
    let source_home = dir.join("sam");
    let mut outcomes = Vec::new();
    let cases = [
        ("/src/site", "/work", "/src/site", "/work"),
        ("/src/site", "/work", "/archive/src/site/x", "/archive/src/site/x"),
        ("/src/site", "/work", "/src/site+old/x", "/src/site+old/x"),
        ("/src/site", "/work", "/src/site.old", "/src/site.old"),
        ("/src/site", "/work", "/src/site/cache/src/site/x", "/work/cache/src/site/x"),
        ("/src/site", "/work", "~/src/site and ../src/site", "~/src/site and ../src/site"),
        ("/src/site", "/work", "In /src/site. See \"/src/site/x\", (/src/site/y) and file:///src/site/z.", "In /work. See \"/work/x\", (/work/y) and file:///work/z."),
        ("/src/site", "/work", "a\n/src/site/x\n+/src/site/y\t/src/site\u{1}/src/site", "a\n/work/x\n+/work/y\t/work\u{1}/work"),
        // What a command printed, in a string of JSON of its own.
        ("/src/site", "/work", "{\"out\":\"/src/site/x\\n/src/site/y\\n\"}", "{\"out\":\"/work/x\\n/work/y\\n\"}"),
        ("/src/site/", "/work", "/src/site/file", "/work/file"),
        ("/src/site", "/work/", "/src/site/file", "/work/file"),
        ("/src/site", "/", "/src/site/file in /src/site", "/file in /"),
        ("/", "/work", "ls / and /etc/hosts", "ls / and /etc/hosts"),
        ("/", "/work", "/", "/"),
    ];
    for (n, (from, to, told, _)) in cases.into_iter().enumerate() {
        let source = crate::harness::claude_transcript(&source_home, if from == "/" { from } else { from.trim_end_matches('/') }, REPORTED);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, format!("{}\n", serde_json::json!({"cwd":from,"told":told}))).unwrap();
        let store = crate::conversations::Store::of(&dir.join(format!("kim-{n}")), to, &Default::default(), &dir.join("reads"));
        let imported = crate::harness::import_session(CliKind::Claude, &source_home, &store, REPORTED, from, to).map(|imported| {
            let record: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&imported.transcript_path).unwrap()).unwrap();
            // (Where the next start looks for it: Claude Code's folder for the one it runs in.)
            let folder = if to == "/" { to } else { to.trim_end_matches('/') };
            let its = imported.transcript_path == crate::harness::claude_transcript(&dir.join(format!("kim-{n}")), folder, REPORTED);
            (record["cwd"].as_str().unwrap().trim_end_matches('/').to_owned(), record["told"].as_str().unwrap().to_owned(), its)
        });
        outcomes.push(imported);
    }
    assert_eq!(outcomes, cases.map(|(_, to, _, told)| Ok((to.trim_end_matches('/').to_owned(), told.to_owned(), true))));
}

/// `events`, each a line of a rollout, told at the end of `record`.
fn tell(record: &Path, events: &[serde_json::Value]) {
    let told: String = events.iter().map(|payload| format!("{}\n", serde_json::json!({"type":"event_msg","payload":payload}))).collect();
    std::io::Write::write_all(&mut std::fs::File::options().append(true).open(record).unwrap(), told.as_bytes()).unwrap();
}

/// A turn begun and ended in `words`, as a rollout tells it.
fn a_turn(id: &str, words: &str) -> [serde_json::Value; 2] {
    [serde_json::json!({"type":"task_started","turn_id":id}), serde_json::json!({"type":"task_complete","turn_id":id,"last_agent_message":words})]
}

/// The watch has looked at b-1 twice more: whatever was there before is read by then.
fn looked_at(eng: &ArmadaEngine) {
    for _ in 0..2 {
        eng.look_hold.hold(("site".into(), "b-1".into()));
        let held = Release(&eng.look_hold);
        assert!(eng.look_hold.reached(60));
        looked(eng, held);
    }
}

/// What was told of b-1's turns' ends: their words, those of one that had any.
fn words_told(eng: &Arc<ArmadaEngine>) -> Vec<String> {
    events_of(eng, EventKind::AgentIdle).into_iter().filter(|event| event.handle.as_deref() == Some("b-1")).filter_map(|event| event.last_message).collect()
}

/// The path of b-1's record is never taken out of it, until [`allow_saves`].
fn refuse_to_forget_the_path(eng: &ArmadaEngine) {
    let named = |row: &str| format!("json_extract({row}.lineage_json, '$.transcript_path')");
    let when = format!("NEW.handle = 'b-1' AND {} IS NOT NULL AND {} IS NULL", named("OLD"), named("NEW"));
    let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
    sql.execute_batch(&format!("CREATE TRIGGER refuse_saves BEFORE UPDATE ON agents WHEN {when} BEGIN SELECT RAISE(ABORT, 'failed save'); END;")).unwrap();
}

#[test]
fn a_codex_header_changed_in_place_does_not_authorize_later_turns() {
    use std::os::unix::fs::FileExt as _;
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, record) = codex_at_its_prompt(&eng, &dir);
    let header = serde_json::json!({"description":"x".repeat(2048), "type":"session_meta", "payload":{"id":RECORDED,"cwd":work}}).to_string();
    std::fs::write(&record, format!("{header}\n")).unwrap();
    looked_at(&eng);
    tell(&record, &a_turn("first", "First answer."));
    until("original conversation answered", 30, &|| words_told(&eng) == ["First answer."]);
    let file = std::fs::OpenOptions::new().write(true).open(&record).unwrap();
    file.write_all_at(REPORTED.as_bytes(), header.find(RECORDED).unwrap() as u64).unwrap();
    looked_at(&eng);
    tell(&record, &a_turn("second", "Another conversation."));
    looked_at(&eng);
    assert_eq!(words_told(&eng), ["First answer."]);
}

#[test]
fn harness_fix12_the_watch_reads_no_turn_of_another_conversations_rollout() {
    let mut outcomes = Vec::new();
    for case in ["another conversation's in its place", "another folder's in its place", "another conversation's written over it", "a copy of its own", "its own, put back"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, record) = codex_at_its_prompt(&eng, &dir);
        tell(&record, &a_turn("first", "Its first words."));
        until("its first turn is told", 30, &|| !words_told(&eng).is_empty());
        let its = std::fs::read(&record).unwrap();
        let header = match case {
            "another folder's in its place" => serde_json::json!({"id":RECORDED,"cwd":"/work/elsewhere"}),
            "a copy of its own" => serde_json::json!({"id":RECORDED,"cwd":work}),
            _ => serde_json::json!({"id":REPORTED,"cwd":work}),
        };
        let other = rollout(&dir.join("other"), 22, RECORDED, header);
        tell(&other, &a_turn("before", "Words of an hour ago. They make this one as long as the first."));
        if case == "another conversation's written over it" {
            std::fs::write(&record, std::fs::read(&other).unwrap()).unwrap();
        } else {
            std::fs::rename(&other, &record).unwrap();
        }
        looked_at(&eng);
        if case == "its own, put back" {
            std::fs::write(&other, its).unwrap();
            std::fs::rename(&other, &record).unwrap();
            looked_at(&eng);
        }
        tell(&record, &a_turn("next", "The next words."));
        looked_at(&eng);
        let now = eng.db.get_agent("site", "b-1").unwrap();
        let told = words_told(&eng);
        // (Nor as its run ends, which tells the last words its rollout has, or none.)
        std::fs::write(work.join("end"), "").unwrap();
        until("its run has ended", 30, &|| matches!(state_of(&eng), AgentState::Exited { .. }));
        outcomes.push((case, now.state, now.last_message, told, eng.db.get_agent("site", "b-1").unwrap().last_message));
    }
    let (first, next) = (|| "Its first words.".to_owned(), || "The next words.".to_owned());
    let unread = |case| (case, AgentState::Idle, Some(first()), vec![first()], None);
    let read = |case| (case, AgentState::Idle, Some(next()), vec![first(), next()], Some(next()));
    assert_eq!(
        outcomes,
        [
            unread("another conversation's in its place"),
            unread("another folder's in its place"),
            unread("another conversation's written over it"),
            read("a copy of its own"),
            read("its own, put back")
        ]
    );
}

#[test]
fn harness_fix12_a_turns_last_words_are_of_the_file_found_to_be_its_own() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, record) = codex_at_its_prompt(&eng, &dir);
    // (No path is named, so its turn is followed by its screen alone.)
    eng.db.update_agent("site", "b-1", |agent| agent.lineage.transcript_path = None).unwrap();
    show(&work, 1, CODEX_WORKING);
    until("its turn is under way", 30, &|| state_of(&eng) == AgentState::Working);
    tell(&record, &a_turn("its-own", "Its own words."));
    let other = rollout(&dir.join("other"), 22, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
    tell(&other, &a_turn("another", "Words of another file."));
    eng.record_hold.hold(("site".into(), "b-1".into()));
    let held = Release(&eng.record_hold);
    show(&work, 2, CODEX_AT_REST);
    assert!(eng.record_hold.reached(60));
    std::fs::rename(&other, &record).unwrap();
    looked(&eng, held);
    let now = eng.db.get_agent("site", "b-1").unwrap();
    assert_eq!((now.state, now.last_message.as_deref(), now.lineage.transcript_path), (AgentState::Idle, Some("Its own words."), None));
}

#[test]
fn harness_fix12_a_start_tells_of_a_claude_record_in_a_folder_whose_name_is_not_text() {
    use std::os::unix::ffi::OsStringExt;
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    let folder = eng.home_dir.join(".claude/projects").join(std::ffi::OsString::from_vec(b"\xff".to_vec()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(format!("{RECORDED}.jsonl")), "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Review the work\"}}\n").unwrap();
    current(&eng, RECORDED);
    let started = std::thread::scope(|scope| scope.spawn(|| start(&eng, "b-1")).join().map(|reply| reply.error_code));
    let told = events_of(&eng, EventKind::DaemonNotice).into_iter().find_map(|event| event.payload.get("folders").cloned());
    assert_eq!((started.map_err(|_| "it panicked"), told), (Ok(None), Some(serde_json::json!([folder.to_string_lossy()]))));
}

#[test]
fn harness_fix12_a_turn_whose_rollout_is_not_there_ends_by_its_screen() {
    let mut outcomes = Vec::new();
    for case in ["removed", "another conversation's in its place"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, record) = codex_at_its_prompt(&eng, &dir);
        tell(&record, &a_turn("its-own", "")[..1]);
        until("its rollout's turn is seen under way", 30, &|| state_of(&eng) == AgentState::Working);
        show(&work, 1, CODEX_WORKING);
        until("its screen shows it at work", 30, &|| eng.ptys.get("site", "b-1").unwrap().active_screen_text().contains("esc to interrupt"));
        if case == "removed" {
            std::fs::remove_file(&record).unwrap();
        } else {
            let other = rollout(&dir.join("other"), 22, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
            std::fs::rename(other, &record).unwrap();
        }
        looked_at(&eng);
        show(&work, 2, &format!("• Its words on the screen.\r\n\r\n{CODEX_AT_REST}"));
        until("it is at its prompt again", 30, &|| state_of(&eng) == AgentState::Idle);
        let agent = eng.db.get_agent("site", "b-1").unwrap();
        outcomes.push((case, eng.restart_must_defer(&agent), agent.last_message.is_some_and(|words| words.contains("Its words on the screen."))));
    }
    assert_eq!(outcomes, [("removed", false, true), ("another conversation's in its place", false, true)]);
}

#[test]
fn harness_fix12_a_turn_is_read_on_once_its_rollout_can_be_looked_at_again() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (_, record) = codex_at_its_prompt(&eng, &dir);
    let turn = a_turn("its-own", "Its own words.");
    tell(&record, &turn[..1]);
    until("its rollout's turn is seen under way", 30, &|| state_of(&eng) == AgentState::Working);
    readable(record.parent().unwrap(), false);
    looked_at(&eng);
    readable(record.parent().unwrap(), true);
    let meanwhile = state_of(&eng);
    tell(&record, &turn[1..]);
    // The watch saves Idle before it appends the event with the final words.
    until("its turn's end is told", 30, &|| !words_told(&eng).is_empty());
    assert_eq!(state_of(&eng), AgentState::Idle);
    assert_eq!((meanwhile, words_told(&eng)), (AgentState::Working, vec!["Its own words.".to_owned()]));
}

#[test]
fn harness_fix12_a_late_look_takes_out_no_path_named_since() {
    let mut outcomes = Vec::new();
    for case in ["nothing since", "by a turn's end of its own run", "by the start of another run", "by a person's choice"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, record) = codex_at_its_prompt(&eng, &dir);
        let look = eng.db.get_agent("site", "b-1").unwrap();
        assert_eq!(look.lineage.transcript_path.as_deref(), record.to_str());
        let mut read = crate::engine::LookRead::for_pty(&look, &run_of(&eng).unwrap().pty_id);
        read.record = crate::conversations::RecordFile::recorded(CliKind::Codex, record.clone()).unwrap();
        // The look has saved the path, and the disk is slow to say what is there.
        let (late, meanwhile) = (eng.clone(), (work.clone(), record.clone()));
        crate::conversations::AT_RECORD_LOOKED_FOR.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let (eng, (work, record)) = (late.clone(), meanwhile.clone());
                std::thread::spawn(move || {
                    put_another(&record);
                    match case {
                        "by a turn's end of its own run" => two_turns(&eng, &work),
                        "by the start of another run" => {
                            stop(&eng, "b-1");
                            assert!(start(&eng, "b-1").ok);
                        }
                        "by a person's choice" => {
                            stop(&eng, "b-1");
                            assert!(choose(&eng, "b-1", Some(RECORDED)).ok);
                        }
                        _ => {}
                    }
                })
                .join()
                .unwrap();
            }));
        });
        // (None where another run has begun: the look is let go.)
        let _ = eng.save_look(look, &mut read);
        crate::conversations::AT_RECORD_LOOKED_FOR.with(|hook| *hook.borrow_mut() = None);
        outcomes.push((case, eng.db.get_agent("site", "b-1").unwrap().lineage.transcript_path.is_some()));
    }
    assert_eq!(outcomes, [("nothing since", false), ("by a turn's end of its own run", true), ("by the start of another run", true), ("by a person's choice", true)]);
}

#[test]
fn harness_fix12_a_path_that_could_not_be_taken_out_is_taken_out_later() {
    let mut outcomes = Vec::new();
    for road in ["its turn's end", "its start"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, record) = codex_at_its_prompt(&eng, &dir);
        let named = || eng.db.get_agent("site", "b-1").unwrap().lineage.transcript_path.is_some();
        if road == "its turn's end" {
            show(&work, 1, CODEX_WORKING);
            until("its turn is under way", 30, &|| state_of(&eng) == AgentState::Working);
            eng.record_hold.hold(("site".into(), "b-1".into()));
            let held = Release(&eng.record_hold);
            show(&work, 2, CODEX_AT_REST);
            assert!(eng.record_hold.reached(60));
            put_another(&record);
            refuse_to_forget_the_path(&eng);
            looked(&eng, held);
        } else {
            stop(&eng, "b-1");
            eng.start_hold.hold(("site".into(), "b-1".into()));
            let held = Release(&eng.start_hold);
            std::thread::scope(|scope| {
                let new = scope.spawn(|| start(&eng, "b-1"));
                assert!(eng.start_hold.reached(60));
                put_another(&record);
                refuse_to_forget_the_path(&eng);
                drop(held);
                let started = new.join().unwrap();
                assert!(started.ok, "{started:?}");
            });
        }
        let kept = (named(), eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id);
        allow_saves(eng.db.path());
        until("the path is taken out", 30, &|| !named());
        outcomes.push((road, kept));
    }
    let refused = |road| (road, (true, Some(RECORDED.to_owned())));
    assert_eq!(outcomes, [refused("its turn's end"), refused("its start")]);
}

#[test]
fn harness_fix12_a_claude_import_is_found_again_however_its_folder_is_named() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]).to_string_lossy().into_owned();
    let (source_home, slashed) = (dir.join("sam"), format!("{work}/"));
    let source = crate::harness::claude_transcript(&source_home, "/src/site", REPORTED);
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, "{\"cwd\":\"/src/site\"}\n").unwrap();
    let import = |home: &Path, from: &str| {
        let reply = operator(
            &eng,
            Request::SessionImport {
                tree_id: "site".into(),
                handle: "b-1".into(),
                cli: CliKind::Claude,
                source_home: home.to_string_lossy().into_owned(),
                conversation_id: REPORTED.into(),
                source_cwd: from.into(),
                target_cwd: Some(slashed.clone()),
            },
        );
        let agent = eng.db.get_agent("site", "b-1").unwrap();
        (reply.error, agent.manifest.cwd, agent.lineage.transcript_path)
    };
    let its = eng.home_dir.join(".claude/projects").join(crate::harness::claude_project_key(&work)).join(format!("{REPORTED}.jsonl"));
    let imported = || (None, work.clone(), its.to_str().map(str::to_owned));
    assert_eq!([import(&source_home, "/src/site"), import(&eng.home_dir, &slashed)], [imported(), imported()]);
    assert_eq!(std::fs::read_to_string(&its).unwrap(), format!("{}\n", serde_json::json!({"cwd":work})));
}

#[test]
fn harness_fix12_an_import_moves_no_folder_whose_name_goes_on_with_a_mark() {
    let dir = short_test_dir("import-marks");
    let source_home = dir.join("sam");
    let tool = |path: &str| serde_json::json!({"command":["cat", path],"file_path":path}).to_string();
    // A record's lines, and what each is once `/src/site` is `/work`.
    let lines = [
        // Paths of their own, wherever JSON puts one.
        (serde_json::json!({"cwd":"/src/site!old/file"}), serde_json::json!({"cwd":"/src/site!old/file"})),
        (serde_json::json!({"path":"/archive/dir!/src/site/file"}), serde_json::json!({"path":"/archive/dir!/src/site/file"})),
        (serde_json::json!({"file_path":"/src/site, old/file"}), serde_json::json!({"file_path":"/src/site, old/file"})),
        (
            serde_json::json!({"files":["/src/site;old/x", "/src/site=old", "/a:/src/site", "/src/site/x!y"]}),
            serde_json::json!({"files":["/src/site;old/x", "/src/site=old", "/a:/work", "/work/x!y"]}),
        ),
        (serde_json::json!({"changes":{"/src/site/x":1, "/src/site'old/x":2}}), serde_json::json!({"changes":{"/work/x":1, "/src/site'old/x":2}})),
        (serde_json::json!({"arguments":tool("/src/site!old/x")}), serde_json::json!({"arguments":tool("/src/site!old/x")})),
        (serde_json::json!({"arguments":"{\"file_path\":\"/src/site, old/x\"}"}), serde_json::json!({"arguments":"{\"file_path\":\"/src/site, old/x\"}"})),
        (serde_json::json!({"arguments":tool("/src/site/x")}), serde_json::json!({"arguments":tool("/work/x")})),
        // In words, and in what a command printed.
        (serde_json::json!("See /archive/dir!/src/site/x"), serde_json::json!("See /archive/dir!/src/site/x")),
        (serde_json::json!("See /src/site!old and more"), serde_json::json!("See /src/site!old and more")),
        (serde_json::json!("See /src/site,old/x and more"), serde_json::json!("See /src/site,old/x and more")),
        (
            serde_json::json!("#!/src/site/run\nIn /src/site! See <cwd>/src/site</cwd>, /src/site:12: and PATH=/bin:/src/site:/usr/bin"),
            serde_json::json!("#!/work/run\nIn /work! See <cwd>/work</cwd>, /work:12: and PATH=/bin:/work:/usr/bin"),
        ),
        (serde_json::json!("/bin:/src/site:/usr/bin"), serde_json::json!("/bin:/work:/usr/bin")),
        (serde_json::json!({"out":"{\"at\":\"/src/site/x\\n\",\"said\":\"in \\\"/src/site\\\"\"}"}), serde_json::json!({"out":"{\"at\":\"/work/x\\n\",\"said\":\"in \\\"/work\\\"\"}"})),
    ];
    let source = crate::harness::claude_transcript(&source_home, "/src/site", REPORTED);
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, lines.iter().map(|(line, _)| format!("{line}\n")).collect::<String>()).unwrap();
    let store = crate::conversations::Store::of(&dir.join("kim"), "/work", &Default::default(), &dir.join("reads"));
    let imported = crate::harness::import_session(CliKind::Claude, &source_home, &store, REPORTED, "/src/site", "/work").unwrap();
    let written: Vec<serde_json::Value> = std::fs::read_to_string(imported.transcript_path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(written, lines.map(|(_, moved)| moved));
}

#[test]
fn harness_fix12_a_resume_is_proven_by_nothing_while_a_rollout_held_cannot_be_read() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, record) = codex_at_its_prompt(&eng, &dir);
    let sessions = eng.store_of(&eng.db.get_agent("site", "b-1").unwrap().manifest).codex_sessions();
    let newer = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
    std::fs::File::options().write(true).open(&record).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000)).unwrap();
    std::fs::write(work.join("hold-too"), newer.to_str().unwrap()).unwrap();
    holds(&work, &record);
    let may_be_read = |may: bool| std::fs::set_permissions(&newer, std::os::unix::fs::PermissionsExt::from_mode(if may { 0o600 } else { 0 })).unwrap();
    let a_turn_by_its_screen = |turn: usize| {
        show(&work, turn, CODEX_WORKING);
        until("its turn is under way", 30, &|| state_of(&eng) == AgentState::Working);
        show(&work, turn + 1, CODEX_AT_REST);
        until("the turn's end is saved", 30, &|| state_of(&eng) != AgentState::Working);
        looked_at(&eng);
        let lineage = eng.db.get_agent("site", "b-1").unwrap().lineage;
        let unproven = events_of(&eng, EventKind::DaemonNotice).iter().any(|event| event.payload["resume_unproven"] == true);
        (lineage.conversation_id, lineage.resume_verified, unproven, events_of(&eng, EventKind::ResumeMismatch).len())
    };
    may_be_read(false);
    let unread = a_turn_by_its_screen(1);
    may_be_read(true);
    let read = a_turn_by_its_screen(3);
    assert_eq!([unread, read], [(Some(RECORDED.to_owned()), false, false, 0), (Some(REPORTED.to_owned()), false, false, 1)]);
}

#[test]
fn harness_fix12_a_run_may_hold_more_rollouts_than_the_daemon_can_open() {
    use std::os::fd::AsRawFd;
    if !alone("harness_change_tests::harness_fix12_a_run_may_hold_more_rollouts_than_the_daemon_can_open") {
        return;
    }
    let dir = short_test_dir("held-many");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let cwd = work.to_str().unwrap();
    let store = crate::conversations::Store::of(&dir.join("home"), cwd, &Default::default(), &dir.join("reads"));
    let ids: Vec<String> = (0..40).map(|n| format!("12345678-0000-7000-8000-{n:012}")).collect();
    let _open: Vec<_> = (1..)
        .zip(&ids)
        .map(|(written, id)| {
            let file = std::fs::File::options().read(true).write(true).open(rollout(&store.codex_sessions(), 22, id, serde_json::json!({"id":id,"cwd":work}))).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(written)).unwrap();
            file
        })
        .collect();
    // (This process stands for the run and for the daemon.)
    let held_with_room_for = |more: i32| {
        let next = std::fs::File::open("/dev/null").unwrap().as_raw_fd();
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: this process's own limit, into a struct of ours.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
        limit.rlim_cur = (next + more) as libc::rlim_t;
        // SAFETY: this process's own limit lowered, its hard limit as it was.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        crate::conversations::held_now(CliKind::Codex, &store, cwd, &[std::process::id()], Some(&ids[3]))
    };
    let held = held_with_room_for(6).unwrap();
    let open: Vec<&String> = held.iter().filter(|one| one.record.is_some()).map(|one| &one.id).collect();
    assert_eq!((held.len(), open), (40, vec![&ids[3], &ids[39]]));
    drop(held);
    // Not one can be opened: that is no word that the run holds none.
    assert_eq!(held_with_room_for(1).map(|held| held.len()).map_err(|error| error.raw_os_error()), Err(Some(libc::EMFILE)));
}

#[test]
fn harness_fix12_choosing_the_conversation_recorded_names_its_rollout_as_it_is_now() {
    use std::os::unix::ffi::OsStringExt;
    let mut outcomes = Vec::new();
    for case in ["moved to another day's folder", "moved into a folder whose name isn't text"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let header = serde_json::json!({"id":RECORDED,"cwd":work});
        let before = rollout(&sessions, 20, RECORDED, header.clone());
        current(&eng, RECORDED);
        report_uncertain(&eng, REPORTED);
        eng.db
            .update_agent("site", "b-1", |agent| {
                agent.lineage.transcript_path = before.to_str().map(str::to_owned);
                agent.lineage.step_count = 7;
            })
            .unwrap();
        let folder = if case == "moved to another day's folder" { "21".into() } else { std::ffi::OsString::from_vec(b"\xff".to_vec()) };
        let now = before.ancestors().nth(2).unwrap().join(folder).join(before.file_name().unwrap());
        std::fs::create_dir_all(now.parent().unwrap()).unwrap();
        std::fs::rename(&before, &now).unwrap();
        let chosen = choose(&eng, "b-1", Some(RECORDED));
        let lineage = eng.db.get_agent("site", "b-1").unwrap().lineage;
        let row = listed(&eng).into_iter().find(|row| row.id == RECORDED).unwrap();
        let its = now.to_str().map(str::to_owned);
        outcomes.push((case, chosen.error_code, lineage.unsure.is_none(), lineage.step_count, lineage.transcript_path == its, row.there && row.transcript_path == its));
    }
    let named = |case| (case, None, true, 7, true, true);
    assert_eq!(outcomes, [named("moved to another day's folder"), named("moved into a folder whose name isn't text")]);
}

#[test]
fn a_handover_reports_the_model_from_the_transcript_it_copied() {
    use std::io::Write;
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, sessions) = codex_agent(&eng, &dir);
    let record = rollout(&sessions, 22, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
    let model = |id| serde_json::json!({"type":"turn_context", "payload":{"model":id}});
    writeln!(std::fs::OpenOptions::new().append(true).open(&record).unwrap(), "{}", model("kept-model")).unwrap();
    current(&eng, RECORDED);
    crate::engine::change_harness::AFTER_HANDOVER_COPY.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let other = record.with_extension("other");
            std::fs::write(&other, format!("{}\n", model("foreign-model"))).unwrap();
            std::fs::rename(other, record).unwrap();
        }));
    });
    let changed = change_to_claude(&eng);
    assert!(changed.ok, "{changed:?}");
    let items = eng.db.list_inbox("site", "b-1", false).unwrap();
    let words = &items.iter().find(|item| item.kind == InboxKind::HarnessHandover).unwrap().body;
    assert!(words.contains("kept-model") && !words.contains("foreign-model"), "{words}");
    assert!(!words.contains("Read the transcript in full"), "{words}");
}

#[test]
fn harness_fix12_a_handover_names_no_path_that_text_cannot_say() {
    use std::os::unix::ffi::OsStringExt;
    let mut outcomes = Vec::new();
    for case in ["one that text can say", "one that it can't"] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, sessions) = codex_agent(&eng, &dir);
        let mut record = rollout(&sessions, 22, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
        if case == "one that it can't" {
            let folder = record.parent().unwrap().with_file_name(std::ffi::OsString::from_vec(b"\xff".to_vec()));
            std::fs::rename(record.parent().unwrap(), &folder).unwrap();
            record = folder.join(record.file_name().unwrap());
        }
        current(&eng, RECORDED);
        let changed = change_to_claude(&eng);
        assert!(changed.ok, "{changed:?}");
        let words = eng.db.list_inbox("site", "b-1", false).unwrap().into_iter().map(|item| item.body).find(|body| body.contains("You are taking over")).unwrap();
        outcomes.push((case, words.contains(&*record.to_string_lossy()), words.contains("Read the transcript in full"), words.contains("Read the plain-text copy in full")));
    }
    assert_eq!(outcomes, [("one that text can say", true, true, false), ("one that it can't", false, false, true)]);
}

/// b-1, a stopped Pi agent changed to Claude Code, started, and stopped again before its
/// handover was given: its folder, its conversation, and the handover's id.
fn changed_with_its_handover_waiting(eng: &Arc<ArmadaEngine>, dir: &Path) -> (PathBuf, String, String) {
    let work = with_fake_claude(eng, dir, "exec sleep 3600", Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Pi, dir.join("fake-claude"));
    eng.db.update_agent("site", "b-1", |agent| agent.manifest.cli = CliKind::Pi).unwrap();
    current(eng, RECORDED);
    let changed = change_to_claude(eng);
    assert!(changed.ok, "{changed:?}");
    if eng.ptys.get("site", "b-1").is_none() {
        let started = start(eng, "b-1");
        assert!(started.ok, "{started:?}");
    }
    let first = eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.unwrap();
    claude_record(eng, &work, &first);
    stop(eng, "b-1");
    let handover = waiting_handover(eng).expect("its handover was given already");
    (work, first, handover)
}

/// The id of the handover queued for b-1.
fn waiting_handover(eng: &ArmadaEngine) -> Option<String> {
    let waits = eng.db.handover_pending("site", "b-1").unwrap();
    let queued = eng.db.list_undelivered_inbox("site", "b-1").unwrap().into_iter().find(|item| item.kind == InboxKind::HarnessHandover).map(|item| item.id);
    assert_eq!(waits, queued.is_some());
    queued
}

/// REPORTED, begun from conversation `from` by a `/clear` the daemon didn't hear.
fn cleared_unheard(eng: &ArmadaEngine, work: &Path, from: &str) {
    let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), REPORTED);
    let begun = serde_json::json!({"type":"derived-from","sessions":[{"id":from,"via":"clear"}]});
    let turn = serde_json::json!({"type":"user","sessionId":REPORTED,"message":{"role":"user","content":"Sort the pears"}});
    std::fs::write(path, format!("{begun}\n{turn}\n")).unwrap();
}

/// A handover queued for `handle` of `tree`, as a harness change queues one: its id.
fn queue_handover(eng: &ArmadaEngine, tree: &str, handle: &str) -> String {
    let agent = eng.db.get_agent(tree, handle).unwrap();
    let from = MessageEnvelope::Human { user: UserIdentity { handle: "dana".into(), display_name: "Dana".into(), email: String::new(), auth_level: AuthLevel::LocalPeer { uid: 1000 } }, place: None };
    eng.db.commit_handover(&agent, &from, |_| format!("You are taking over as {handle}."), |_| {}).unwrap().1.id
}

#[test]
fn handover_unsure_a_choice_frees_the_agent_and_its_handover_is_given_at_the_next_start() {
    for choice in [HandoverChoice::Reported, HandoverChoice::Fresh, HandoverChoice::Recorded] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, first, handover) = changed_with_its_handover_waiting(&eng, &dir);
        cleared_unheard(&eng, &work, &first);

        assert_eq!(start(&eng, "b-1").error_code.as_deref(), Some("conversation_to_choose"));
        let chosen = match choice {
            HandoverChoice::Reported => Some(REPORTED),
            HandoverChoice::Fresh => None,
            HandoverChoice::Recorded => Some(first.as_str()),
        };
        let used = choose(&eng, "b-1", chosen);
        assert!(used.ok, "{chosen:?}: {used:?}");
        let lineage = eng.db.get_agent("site", "b-1").unwrap().lineage;
        assert_eq!((lineage.unsure, lineage.conversation_id.as_deref()), (None, chosen));
        assert_eq!(waiting_handover(&eng).as_deref(), Some(&*handover), "the choice touched its handover");

        // Its next run stands at a prompt, and takes the handover as its first message.
        std::fs::write(dir.join("fake-claude"), format!("#!/bin/sh\n{ROADS_FAKE}\n")).unwrap();
        let started = start(&eng, "b-1");
        assert!(started.ok, "{chosen:?}: {started:?}");
        let typed = || std::fs::read_to_string(work.join("b-1.log")).unwrap_or_default();
        until("the line its handover comes with was typed", 75, &|| typed().contains(deliver::FIXED_LINE));
        let argv = std::fs::read_to_string(work.join("b-1.argv")).unwrap();
        let resumed = argv.lines().skip_while(|arg| *arg != "--resume").nth(1);
        assert_eq!(resumed, chosen, "{argv}");
        let given = hook(&eng, serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":deliver::FIXED_LINE})).unwrap_or_default();
        eng.request_answered(true);
        assert!(given.contains(&format!("id {handover}]")) && given.contains("You are taking over as b-1"), "{given}");
        assert_eq!(waiting_handover(&eng), None);
    }
}

#[test]
fn a_person_can_go_back_to_the_parent_immediately_after_a_reported_clear() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, NAMED_CLAUDE, Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    use_recorded(&eng);
    assert!(start(&eng, "b-1").ok);
    hooked(&eng, &harness_caller(&eng), CliKind::Claude, serde_json::json!({"hook_event_name":"SessionStart","source":"clear","session_id":REPORTED}));
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
    stop(&eng, "b-1");
    cleared_unheard(&eng, &work, RECORDED);
    use_recorded(&eng);
    let resumed = start(&eng, "b-1");
    assert!(resumed.ok, "{resumed:?}");
}

#[test]
fn a_parent_choice_survives_a_failed_save_but_never_hides_a_later_clear() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, "exec sleep 3600", Default::default(), vec![]);
    current(&eng, RECORDED);
    claude_record(&eng, &work, RECORDED);
    cleared_unheard(&eng, &work, RECORDED);
    let ask = |id: &str| {
        assert_eq!(start(&eng, "b-1").error_code.as_deref(), Some("conversation_to_choose"));
        let unsure = eng.db.get_agent("site", "b-1").unwrap().lineage.unsure.unwrap();
        assert_eq!(unsure.reported.as_deref(), Some(id));
    };
    ask(REPORTED);
    assert!(choose(&eng, "b-1", Some(RECORDED)).ok);
    refuse_saves(&eng);
    let refused = choose(&eng, "b-1", None);
    allow_saves(eng.db.path());
    assert!(!refused.ok, "{refused:?}");
    let resumed = start(&eng, "b-1");
    assert!(resumed.ok, "{resumed:?}");
    stop(&eng, "b-1");

    // A new file under the old ID, then a child with a new ID.
    let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), REPORTED);
    std::fs::rename(&path, path.with_extension("old")).unwrap();
    cleared_unheard(&eng, &work, RECORDED);
    ask(REPORTED);
    assert!(choose(&eng, "b-1", Some(RECORDED)).ok);
    let row = serde_json::json!({"type":"derived-from","sessions":[{"id":RECORDED,"via":"clear"}]});
    std::fs::write(
        path.with_file_name("second-clear.jsonl"),
        format!(
            "{row}
"
        ),
    )
    .unwrap();
    ask("second-clear");
    assert!(choose(&eng, "b-1", Some(RECORDED)).ok);
    let resumed = start(&eng, "b-1");
    assert!(resumed.ok, "{resumed:?}");
}

#[test]
fn handover_unsure_a_choice_waits_for_the_handover_unless_a_start_would_ask() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, first, handover) = changed_with_its_handover_waiting(&eng, &dir);
    let before = eng.db.get_agent("site", "b-1").unwrap().lineage;
    for chosen in [Some(&*first), None] {
        assert_eq!(choose(&eng, "b-1", chosen).error_code.as_deref(), Some("handover_waiting"));
    }
    claude_record(&eng, &work, REPORTED);
    assert_eq!(import(&eng, "b-1", &work).error_code.as_deref(), Some("handover_waiting"));
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage, before);

    // A start goes afresh, asking nothing, where the conversation it named never began.
    cleared_unheard(&eng, &work, &first);
    let transcript = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), &first);
    std::fs::remove_file(transcript).unwrap();
    assert!(before.fresh_unconfirmed);
    assert_eq!(choose(&eng, "b-1", Some(REPORTED)).error_code.as_deref(), Some("handover_waiting"));

    // Nobody has pressed Start, so its record isn't marked. A start would ask all the same.
    claude_record(&eng, &work, &first);
    let used = choose(&eng, "b-1", Some(REPORTED));
    assert!(used.ok, "{used:?}");
    assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
    assert_eq!(waiting_handover(&eng), Some(handover));
}

#[test]
fn handover_unsure_a_choice_is_refused_once_a_late_report_settles_the_conversation() {
    for marked in [true, false] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, first, handover) = changed_with_its_handover_waiting(&eng, &dir);
        cleared_unheard(&eng, &work, &first);
        if marked {
            assert_eq!(start(&eng, "b-1").error_code.as_deref(), Some("conversation_to_choose"));
        }
        let (contended, waiting) = std::sync::mpsc::channel();
        let settling = eng.lock_conversation_starts();
        let (settled, used) = std::thread::scope(|scope| {
            let (eng, first) = (&*eng, &*first);
            let choosing = scope.spawn(move || {
                crate::engine::follow::STARTS_CONTENDED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || contended.send(()).unwrap())));
                choose(eng, "b-1", Some(first))
            });
            waiting.recv_timeout(REACHED_WITHIN).unwrap();
            // What a `/clear` followed late saves, with the same lock held.
            let settled = eng
                .db
                .update_agent("site", "b-1", |agent| {
                    let at = now_ms().max(agent.lineage.conversation_since_ms.unwrap_or_default() + 1);
                    agent.lineage.moved_to(REPORTED, None, ConversationChange::Clear, at, CliKind::Claude);
                    agent.lineage.conversation_since_ms = Some(at);
                    agent.lineage.unsure = None;
                })
                .unwrap();
            drop(settling);
            (settled.lineage, choosing.join().unwrap())
        });
        assert_eq!(used.error_code.as_deref(), Some("handover_waiting"), "marked {marked}: {used:?}");
        assert_eq!(eng.db.get_agent("site", "b-1").unwrap().lineage, settled);
        assert_eq!(waiting_handover(&eng), Some(handover));
    }
}

#[test]
fn a_handover_waiting_on_a_refused_codex_record_can_start_afresh() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, sessions) = codex_agent(&eng, &dir);
    current(&eng, RECORDED);
    rollout(&sessions, 22, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
    let handover = queue_handover(&eng, "site", "b-1");
    assert_eq!(choose(&eng, "b-1", None).error_code.as_deref(), Some("handover_waiting"));
    rollout(&sessions, 22, RECORDED, serde_json::json!({"id":REPORTED,"cwd":work}));
    assert_eq!(start(&eng, "b-1").error_code.as_deref(), Some("not_its_conversation"));
    let fresh = choose(&eng, "b-1", None);
    assert!(fresh.ok, "{fresh:?}");
    assert_eq!(waiting_handover(&eng), Some(handover));
    assert!(eng.db.get_agent("site", "b-1").unwrap().lineage.conversation_id.is_none());
}

#[test]
fn handover_unsure_a_choice_passes_over_a_report_that_cannot_be_checked() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, sessions) = codex_agent(&eng, &dir);
    let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
    let day_before = sessions.join("2026/12/22");
    assert!(start(&eng, "b-1").ok);
    let handover = queue_handover(&eng, "site", "b-1");
    readable(&day_before, false);
    hooked(&eng, &agent_caller(&eng, "site", "b-1"), CliKind::Codex, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":record}));
    let unread = started_again(&eng).0;
    let used = choose(&eng, "b-1", None);
    let kept = waiting_handover(&eng);
    let next = next_start(&eng);
    readable(&day_before, true);
    assert_eq!(unread.as_deref(), Some("conversation_unread"));
    assert!(used.ok, "{used:?}");
    assert_eq!(kept, Some(handover));
    assert_eq!(next, (None, None, None));
}

/// b-1, a Codex agent just started, a handover queued for it: a folder of its rollouts beside
/// the one of REPORTED, its hook's report that it is in REPORTED, and the handover's id.
fn codex_with_a_handover(eng: &Arc<ArmadaEngine>, dir: &Path) -> (PathBuf, serde_json::Value, String) {
    let (work, sessions) = codex_agent(eng, dir);
    let record = rollout(&sessions, 23, REPORTED, serde_json::json!({"id":REPORTED,"cwd":work}));
    assert!(start(eng, "b-1").ok);
    let report = serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"transcript_path":record});
    (sessions.join("2026/12/22"), report, queue_handover(eng, "site", "b-1"))
}

#[test]
fn handover_unsure_a_choice_is_refused_once_its_unread_report_is_dealt_with() {
    for anothers in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (day_before, report, handover) = codex_with_a_handover(&eng, &dir);
        neighbour(&eng, CliKind::Codex, &dir.join("work"));
        let caller = agent_caller(&eng, "site", "b-1");
        let untold = eng.hold_end_tells();
        let ((checking, checked, save), (choosing, unread, go_on)) = (pause(), pause());
        let used = std::thread::scope(|scope| {
            let eng = &*eng;
            // The hook's own thread has checked the report, and is about to save REPORTED.
            let hook = scope.spawn(move || {
                crate::engine::hooks::AFTER_CODEX_ROLLOUT_LOOKUP.with(|hook| *hook.borrow_mut() = Some(checking));
                hooked(eng, &caller, CliKind::Codex, report);
            });
            checked.recv_timeout(REACHED_WITHIN).unwrap();
            if anothers {
                assert!(choose(eng, "fork-one", Some(REPORTED)).ok);
            }
            readable(&day_before, false);
            ends_by_itself(eng);
            let choice = scope.spawn(move || {
                crate::engine::follow::AFTER_LAST_RUN_HEARD.with(|hook| *hook.borrow_mut() = Some(choosing));
                choose(eng, "b-1", None)
            });
            unread.recv_timeout(REACHED_WITHIN).unwrap();
            save.send(()).unwrap();
            hook.join().unwrap();
            go_on.send(()).unwrap();
            choice.join().unwrap()
        });
        readable(&day_before, true);
        drop(untold);
        assert_eq!(used.error_code.as_deref(), Some("handover_waiting"), "another's {anothers}: {used:?}");
        assert_eq!(waiting_handover(&eng), Some(handover));
        // A start resumes REPORTED, or begins afresh where that is another agent's now.
        assert_eq!(next_start(&eng), if anothers { (None, None, None) } else { followed() });
    }
}

#[test]
fn handover_unsure_a_refused_choice_drops_no_report_whose_sender_is_looked_for() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (_, report, handover) = codex_with_a_handover(&eng, &dir);
    let caller = agent_caller(&eng, "site", "b-1");
    let (looking, looked, go_on) = pause();
    let used = std::thread::scope(|scope| {
        let eng = &*eng;
        let hook = scope.spawn(move || {
            crate::engine::follow::AFTER_REPORT_PROBE.with(|hook| *hook.borrow_mut() = Some(looking));
            hooked(eng, &caller, CliKind::Codex, report);
        });
        looked.recv_timeout(REACHED_WITHIN).unwrap();
        stop(eng, "b-1");
        let used = choose(eng, "b-1", None);
        go_on.send(()).unwrap();
        hook.join().unwrap();
        used
    });
    assert_eq!(used.error_code.as_deref(), Some("handover_waiting"), "{used:?}");
    assert_eq!(waiting_handover(&eng), Some(handover));
    assert_eq!(next_start(&eng), followed());
}

#[test]
#[ignore = "live: private account host and a stand-in Claude terminal"]
fn handover_unsure_a_managed_choice_its_start_would_refuse_changes_nothing() {
    let Some(root) = isolated_pool("harness_change_tests::handover_unsure_a_managed_choice_its_start_would_refuse_changes_nothing", &["private", "offline", "held"]) else { return };
    let (eng, managed, _saved) = managed_engine(&root, CliKind::Claude);
    eng.agy_auth.override_cli(CliKind::Claude, write_fake_script(&root, "claude", "#!/bin/sh\nexec cat\n"));
    let work = root.join("work").to_string_lossy().into_owned();
    std::fs::create_dir(&work).unwrap();
    let ask_of = |request| ask(&eng, &CallerContext::operator(), request);
    assert!(ask_of(Request::AgentUpsert { manifest: AgentManifest::minimal("t", "kim", CliKind::Claude, &work), start_now: false }).ok);
    let start = || ask_of(Request::AgentStart { tree_id: "t".into(), handle: "kim".into() });
    let choose = |id: Option<&str>| ask_of(Request::SessionUse { tree_id: "t".into(), handle: "kim".into(), conversation_id: id.map(str::to_owned), conversation_cli: None });
    let saved = || {
        let agent = eng.db.get_agent("t", "kim").unwrap();
        (agent.lineage, agent.manifest.conversation_id)
    };
    eng.db
        .update_agent("t", "kim", |agent| {
            agent.lineage.conversation_id = Some(RECORDED.into());
            agent.lineage.conversation_cli = Some(CliKind::Claude);
            agent.lineage.conversation_since_ms = Some(0);
        })
        .unwrap();
    queue_handover(&eng, "t", "kim");
    let records = managed.join("projects").join(crate::harness::claude_project_key(&work));
    std::fs::create_dir_all(&records).unwrap();
    let turn = |id: &str| format!("{}\n", serde_json::json!({"type":"user","sessionId":id,"message":{"role":"user","content":"Sort the pears"}}));
    std::fs::write(records.join(format!("{RECORDED}.jsonl")), turn(RECORDED)).unwrap();
    // Cut off before its first turn: Claude Code wrote only what it was begun from.
    let (cleared, begun) = (records.join(format!("{REPORTED}.jsonl")), format!("{}\n", serde_json::json!({"type":"derived-from","sessions":[{"id":RECORDED,"via":"clear"}]})));
    std::fs::write(&cleared, &begun).unwrap();
    let personal = eng.home_dir.join(".claude/projects").join(crate::harness::claude_project_key(&work));
    std::fs::create_dir_all(&personal).unwrap();
    std::fs::write(personal.join("personal.jsonl"), &begun).unwrap();
    let listed = || {
        let reply = ask_of(Request::SessionList { tree_id: "t".into(), handle: "kim".into() });
        let Some(ResponseData::Conversations(rows)) = reply.data else { panic!("{reply:?}") };
        rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
    };
    // Until the account worker verifies its generation, no folder
    // can supply additional sessions.
    assert_eq!(listed(), [RECORDED]);
    let before = saved();
    let deferred = choose(Some(REPORTED));
    assert_eq!((deferred.error_code.as_deref(), deferred.error.as_deref()), (Some("not_its_conversation"), Some(crate::conversations::MANAGED_UNVERIFIED)));
    assert_eq!(saved(), before);
    let asked = start();
    assert_eq!(asked.error_code.as_deref(), Some("conversation_to_choose"), "{asked:?}");
    let sibling = records.join("another-managed.jsonl");
    std::fs::write(&sibling, &begun).unwrap();
    assert_eq!(listed(), [RECORDED, REPORTED, "another-managed"]);
    std::fs::remove_file(sibling).unwrap();

    // The verified folder still belongs to Account Pool when a start is on hold.
    let host = std::env::var("OLO_TEST_POOL_HOST").unwrap();
    match host.as_str() {
        "offline" => {
            std::fs::remove_file(root.join("pool.sock")).unwrap();
            eng.account_holds();
        }
        "held" => eng.status_settings_changed(CliKind::Claude, true),
        _ => {}
    }
    let before = saved();
    let refused = choose(Some(REPORTED));
    assert_eq!((refused.error_code.as_deref(), refused.error.as_deref()), (Some("not_its_conversation"), Some(crate::conversations::MANAGED_UNVERIFIED)));
    assert_eq!(saved(), before);
    // With its first turn written it can be chosen.
    std::fs::write(&cleared, begun + &turn(REPORTED)).unwrap();
    let taken = choose(Some(REPORTED));
    assert!(taken.ok, "{taken:?}");
    assert_eq!(saved().1.as_deref(), Some(REPORTED));
    // So can beginning afresh, from where the refusal left it, and the agent starts.
    eng.db.update_agent("t", "kim", |agent| (agent.lineage, agent.manifest.conversation_id) = before).unwrap();
    let afresh = choose(None);
    assert!(afresh.ok, "{afresh:?}");
    assert_eq!(saved().1, None);
    if host != "private" {
        return;
    }
    let started = start();
    assert!(started.ok, "{started:?}");
    assert!(eng.db.handover_pending("t", "kim").unwrap());
    assert!(ask_of(Request::AgentStop { tree_id: "t".into(), handle: "kim".into(), tree_subtree: false }).ok);
}
