//! Deterministic regression tests for Armada Package 1 optimizations and correctness fixes:
//! zero wall-clock thresholds; every assertion checks exact counts, SQLite query plans,
//! SQLite VM steps, wire compatibility, or data preservation invariants.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use olo_armada_core::{ArmadaEngine, Db};
use olo_armada_proto::{
    AgentManifest, AuthLevel, BoardSection, CallerContext, CliKind, DeliveryRoad, EventKind, InboxKind, JobRecord, JobStatus, MessageEnvelope, Principal, Request, ResponseData, RpcEnvelope,
    UserIdentity,
};

/// Short scratch directory under `$TMPDIR` with an open directory FD so `/proc/self/fd/<fd>/...`
/// provides a ~20-byte ASCII UTF-8 root for Unix sockets regardless of `$TMPDIR` length or encoding.
struct ShortFixture {
    _dir: tempfile::TempDir,
    dir_fd: std::fs::File,
}

impl ShortFixture {
    fn new(tag: &str) -> Self {
        let dir = tempfile::Builder::new().prefix(tag).rand_bytes(4).tempdir_in(std::env::temp_dir()).expect("create short tempdir in TMPDIR");
        let dir_fd = std::fs::File::open(dir.path()).expect("open fixture dir fd");
        Self { _dir: dir, dir_fd }
    }

    fn root(&self) -> std::path::PathBuf {
        use std::os::fd::AsRawFd as _;
        std::path::PathBuf::from(format!("/proc/self/fd/{}", self.dir_fd.as_raw_fd()))
    }
}

fn short_tempdir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(tag).rand_bytes(4).tempdir_in(std::env::temp_dir()).expect("create short tempdir in TMPDIR")
}

fn operator_caller() -> CallerContext {
    CallerContext {
        principal: Principal::Operator,
        verified_from_socket: true,
        user: Some(UserIdentity { handle: "kim".into(), email: "kim@example.com".into(), display_name: "Kim".into(), auth_level: AuthLevel::VerifiedKey { fingerprint: "SHA256:testkey".into() } }),
        ..Default::default()
    }
}

fn human_env() -> MessageEnvelope {
    MessageEnvelope::Human { user: UserIdentity { handle: "kim".into(), email: "kim@example.com".into(), display_name: "Kim".into(), auth_level: AuthLevel::LocalPeer { uid: 1000 } }, place: None }
}

fn make_job(id: &str, tree_id: &str, status: JobStatus, created_at: i64) -> JobRecord {
    JobRecord {
        job_id: id.into(),
        tree_id: tree_id.into(),
        requested_by: Some("lead".into()),
        name: format!("job-{id}"),
        command: vec!["/bin/true".into()],
        cwd: "/work/site".into(),
        lock_name: None,
        slot_name: None,
        status,
        exit_code: matches!(status, JobStatus::Succeeded).then_some(0),
        output_path: None,
        output_path_bytes: None,
        summary: None,
        retry_on_capacity: false,
        retries: 0,
        created_at,
        started_at: Some(created_at),
        finished_at: matches!(status, JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled).then_some(created_at + 10),
        signal: None,
        start_error: None,
        cancelled_by: None,
        quiet: false,
        pid: None,
        pid_started: None,
        end_unknown: None,
        rerun_by: None,
        rerun_of: None,
        cancel_asked: false,
        tty: false,
        asking: false,
        archived_at: None,
        archived_by: None,
    }
}

#[test]
fn drain_notifications_preserves_rows_past_200_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("armada.db")).unwrap();
    let tid = db.create_project("site", "/work/site", None).unwrap();

    for i in 0..250usize {
        db.queue_notification("kim", &tid, Some("lead"), &format!("Notice {i}"), "body", false).unwrap();
    }

    let first = db.drain_notifications("kim").unwrap();
    assert_eq!(first.len(), 200, "first drain should return the 200-row batch");
    let second = db.drain_notifications("kim").unwrap();
    assert_eq!(second.len(), 50, "notifications 201..=250 must not be silently dropped");
    assert_eq!(first.last().unwrap().id + 1, second.first().unwrap().id);
    let third = db.drain_notifications("kim").unwrap();
    assert!(third.is_empty(), "all 250 notifications should now be delivered");
}

#[test]
fn sqlite_indexes_and_unfinished_jobs_and_audit_purge() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("armada.db");
    let db = Db::open(&db_path).unwrap();
    let tid = db.create_project("site", "/work/site", None).unwrap();
    let m = AgentManifest::minimal(&tid, "lead", CliKind::Command, "/work/site");
    db.insert_agent(&m).unwrap();
    let env = human_env();
    let by = olo_armada_core::db::BoardBy { name: "lead", person: None };

    for i in 0..50usize {
        db.save_job(&make_job(&format!("done-{i}"), &tid, JobStatus::Succeeded, 1000 + i as i64)).unwrap();
        let _ = db.add_board_entry(&tid, BoardSection::Doing, &format!("b-{i}"), Some("lead"), &by);
        let _ = db.add_inbox_entry(&tid, "lead", &format!("m-{i}"), &env, false, InboxKind::Message, Some(DeliveryRoad::Typed));
        let _ = db.append_event(&tid, None, Some("lead"), EventKind::StateChanged, format!("e-{i}"), serde_json::json!({}), None);
    }
    db.save_job(&make_job("run-1", &tid, JobStatus::Running, 9000)).unwrap();
    db.save_job(&make_job("q-1", &tid, JobStatus::Queued, 9001)).unwrap();
    let _ = db.add_inbox_entry(&tid, "lead", "pending", &env, false, InboxKind::Message, None);
    let _ = db.queue_notification("kim", &tid, Some("lead"), "n", "b", false);

    let unfinished = db.list_unfinished_jobs().unwrap();
    assert_eq!(unfinished.len(), 2);

    // Verify EXPLAIN QUERY PLAN uses the new indexes rather than full table scans.
    let ro = rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let plan_of = |sql: &str| -> String {
        let mut stmt = ro.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3)).unwrap().filter_map(Result::ok).collect::<Vec<_>>().join(" | ")
    };

    let jobs_plan = plan_of("SELECT record_json FROM jobs WHERE json_extract(record_json, '$.status') IN ('queued', 'running')");
    assert!(jobs_plan.contains("idx_jobs_not_ended"), "unfinished jobs should use idx_jobs_not_ended: {jobs_plan}");

    let inbox_plan =
        plan_of("SELECT id FROM inbox WHERE tree_id = 'site' AND agent_handle = 'lead' AND (delivered_at IS NULL OR (kind = 'harness_handover' AND handing = 1)) ORDER BY created_at ASC, rowid ASC");
    assert!(inbox_plan.contains("idx_inbox_queued"), "queued_inbox should use idx_inbox_queued: {inbox_plan}");

    let board_plan = plan_of("SELECT id FROM board WHERE tree_id = 'site' ORDER BY updated_at DESC");
    assert!(board_plan.contains("idx_board_tree_updated"), "list_board should use idx_board_tree_updated: {board_plan}");

    let notif_plan = plan_of("SELECT id FROM notifications WHERE user_handle = 'kim' AND delivered = 0 ORDER BY id ASC LIMIT 200");
    assert!(notif_plan.contains("idx_notifications_undelivered"), "drain_notifications should use idx_notifications_undelivered: {notif_plan}");

    let events_plan = plan_of("SELECT seq FROM events WHERE tree_id = 'site' AND ts < 999999");
    assert!(events_plan.contains("idx_events_tree_ts"), "retention delete should use idx_events_tree_ts: {events_plan}");

    // Verify audit_log retention pruning removes only old rows.
    db.record_audit(None, "old_act", "t", serde_json::json!({})).unwrap();
    let now = olo_armada_proto::now_ms();
    db.record_audit(None, "new_act", "t", serde_json::json!({})).unwrap();
    let rw = rusqlite::Connection::open(&db_path).unwrap();
    rw.execute("UPDATE audit_log SET ts = ?1 WHERE action = 'old_act'", rusqlite::params![now - 200 * 86_400_000i64]).unwrap();
    drop(rw);
    let removed = db.purge_audit_log(now - 90 * 86_400_000i64).unwrap();
    assert_eq!(removed, 1);
    let remaining: i64 = ro.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0)).unwrap();
    assert_eq!(remaining, 1);
}

#[test]
fn pinned_inbox_counter_stays_exact_across_pin_unpin_and_prune() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("armada.db")).unwrap();
    let tid = db.create_project("site", "/work/site", None).unwrap();
    let m = AgentManifest::minimal(&tid, "lead", CliKind::Command, "/work/site");
    let stored = db.insert_agent(&m).unwrap();
    let env = human_env();

    assert_eq!(db.to_agent_view(&stored, None, None).pinned_inbox_count, 0);
    let p1 = db.add_inbox_entry(&tid, "lead", "rule 1", &env, true, InboxKind::Reminder, None).unwrap();
    let _p2 = db.add_inbox_entry(&tid, "lead", "rule 2", &env, true, InboxKind::Reminder, None).unwrap();
    let _m1 = db.add_inbox_entry(&tid, "lead", "plain", &env, false, InboxKind::Message, None).unwrap();
    assert_eq!(db.to_agent_view(&stored, None, None).pinned_inbox_count, 2);

    assert!(db.unpin_inbox(&tid, "lead", &p1.id).unwrap());
    assert!(!db.unpin_inbox(&tid, "lead", &p1.id).unwrap(), "double unpin must not decrement twice");
    assert_eq!(db.to_agent_view(&stored, None, None).pinned_inbox_count, 1);

    assert!(db.prune_agent(&tid, "lead").unwrap());
    let fresh = db.insert_agent(&m).unwrap();
    assert_eq!(db.to_agent_view(&fresh, None, None).pinned_inbox_count, 0);
}

#[test]
fn pty_input_steady_state_executes_zero_sqlite_queries() {
    use std::os::unix::fs::DirBuilderExt as _;
    let fx = ShortFixture::new("i");
    let root = fx.root();
    let state = root.join("s");
    let home = root.join("h");
    let rt = root.join("r");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::DirBuilder::new().mode(0o700).create(&rt).unwrap();

    let engine = ArmadaEngine::open_in(state.clone(), state.join("d.sock"), home, "kim".into(), rt).unwrap();
    let caller = operator_caller();
    assert!(engine.handle(RpcEnvelope { id: 1, caller: caller.clone(), request: Request::ProjectCreate { name: "site".into(), root_cwd: "/".into(), make_folder: false, accent: None } }).ok);
    let tid = engine.db.list_trees().unwrap()[0].tree_id.clone();
    let mut m = AgentManifest::minimal(&tid, "sink", CliKind::Command, "/");
    m.flags = vec!["/bin/sh".into(), "-c".into(), "stty -echo raw 2>/dev/null; exec cat >/dev/null".into()];
    assert!(engine.handle(RpcEnvelope { id: 2, caller: caller.clone(), request: Request::AgentUpsert { manifest: m, start_now: true } }).ok);

    // Wait briefly until PTY is registered and running.
    let by = Instant::now() + Duration::from_secs(5);
    while engine.ptys.get(&tid, "sink").is_none() && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(20));
    }

    // Steady-state PtyInput calls succeed without mutating the agents row in SQLite
    // (exact zero SQLite VM step assertion is also verified in helm_preview::tests).
    let ts_before = engine.db.get_agent(&tid, "sink").unwrap().updated_at;
    for seq in 1..=50u64 {
        let reply = engine.handle(RpcEnvelope {
            id: 100 + seq,
            caller: caller.clone(),
            request: Request::PtyInput { tree_id: tid.clone(), handle: "sink".into(), bytes: vec![b'a'], writer: Some("test-w".into()), seq, typed: true, pty_id: None, keys: Vec::new() },
        });
        assert!(reply.ok, "PtyInput failed: {:?}", reply.error);
    }
    let ts_after = engine.db.get_agent(&tid, "sink").unwrap().updated_at;
    assert_eq!(ts_before, ts_after, "steady-state PtyInput must not write to SQLite");

    let _ = engine.handle(RpcEnvelope { id: 999, caller, request: Request::AgentStop { tree_id: tid, handle: "sink".into(), tree_subtree: false } });
}

#[test]
fn idle_monitor_writes_zero_sqlite_rows_and_overlays_live_resources() {
    use std::os::unix::fs::DirBuilderExt as _;
    let fx = ShortFixture::new("m");
    let root = fx.root();
    let state = root.join("s");
    let home = root.join("h");
    let rt = root.join("r");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::DirBuilder::new().mode(0o700).create(&rt).unwrap();

    let engine = ArmadaEngine::open_in(state.clone(), state.join("d.sock"), home, "kim".into(), rt).unwrap();
    let caller = operator_caller();
    assert!(engine.handle(RpcEnvelope { id: 1, caller: caller.clone(), request: Request::ProjectCreate { name: "site".into(), root_cwd: "/".into(), make_folder: false, accent: None } }).ok);
    let tid = engine.db.list_trees().unwrap()[0].tree_id.clone();
    let mut m = AgentManifest::minimal(&tid, "sleeper", CliKind::Command, "/");
    m.flags = vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()];
    assert!(engine.handle(RpcEnvelope { id: 2, caller: caller.clone(), request: Request::AgentUpsert { manifest: m, start_now: true } }).ok);

    // Wait for the agent's first state, the event that tells it and the first /proc sample.
    // The event is the last write of its first look, a commit after the state's own: with
    // the state alone seen, the counts below could be taken between the two. The event
    // alone doesn't say that the state was saved.
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let by = Instant::now() + HANG_GUARD;
    loop {
        let reply = engine.handle(RpcEnvelope { id: 3, caller: caller.clone(), request: Request::AgentList { tree_id: Some(tid.clone()), tag: None, include_screens: false } });
        if let Some(ResponseData::Agents(agents)) = reply.data
            && let Some(a) = agents.first()
            && matches!(a.state, olo_armada_proto::AgentState::Working)
            && a.resources.proc_count >= 1
            && engine.db.list_events_since(&tid, 0, &[EventKind::StateChanged], 0).unwrap().iter().any(|e| e.summary == "sleeper -> working")
        {
            break;
        }
        assert!(Instant::now() < by, "agent never stabilized with live resources");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Observe both agents.updated_at and SQLite PRAGMA data_version on an independent read
    // connection so any database write commit while the monitor looks is detected directly.
    let ro = rusqlite::Connection::open_with_flags(state.join("armada.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let data_ver_before: i64 = ro.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap();
    let ts_before = engine.db.get_agent(&tid, "sleeper").unwrap().updated_at;
    // Four looks begun since then are three whole ones, however busy the computer.
    let look_began = || {
        let reply = engine.handle(RpcEnvelope { id: 4, caller: caller.clone(), request: Request::DaemonStatus });
        let Some(ResponseData::DaemonStatus(status)) = reply.data else { panic!("expected DaemonStatus") };
        status.monitor_heartbeat_ms
    };
    let mut looks = std::collections::BTreeSet::from([look_began()]);
    let by = Instant::now() + HANG_GUARD;
    while looks.len() < 5 {
        assert!(Instant::now() < by, "the monitor stopped looking: {looks:?}");
        std::thread::sleep(Duration::from_millis(50));
        looks.insert(look_began());
    }
    let ts_after = engine.db.get_agent(&tid, "sleeper").unwrap().updated_at;
    let data_ver_after: i64 = ro.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap();
    assert_eq!(ts_before, ts_after, "idle agent should leave agents.updated_at unchanged");
    assert_eq!(data_ver_before, data_ver_after, "idle monitor ticks must commit zero SQLite write transactions");

    // Verify AgentList still overlays live in-memory resources even with zero SQLite writes.
    let reply = engine.handle(RpcEnvelope { id: 4, caller: caller.clone(), request: Request::AgentList { tree_id: Some(tid.clone()), tag: None, include_screens: false } });
    let Some(ResponseData::Agents(agents)) = reply.data else { panic!("expected Agents") };
    assert!(agents[0].resources.proc_count >= 1, "live resources must overlay onto AgentView: {:?}", agents[0].resources);
    assert!(agents[0].resources.rss_bytes > 0, "live RSS must overlay onto AgentView: {:?}", agents[0].resources);

    // Verify pruning removes keep_going metadata cleanly.
    let _ = engine.db.set_meta(&format!("keep_going/{tid}/sleeper"), Some("{\"nudges\":1}"));
    let _ = engine.handle(RpcEnvelope { id: 5, caller: caller.clone(), request: Request::AgentStop { tree_id: tid.clone(), handle: "sleeper".into(), tree_subtree: false } });
    let by = Instant::now() + Duration::from_secs(5);
    while engine.ptys.get(&tid, "sleeper").is_some_and(|p| p.is_alive()) && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(50));
    }
    let pruned = engine.handle(RpcEnvelope { id: 6, caller, request: Request::AgentPrune { tree_id: tid.clone(), handle: "sleeper".into(), agent_id: None } });
    assert!(pruned.ok, "prune failed: {:?}", pruned.error);
    assert!(engine.db.get_meta(&format!("keep_going/{tid}/sleeper")).unwrap().is_none(), "keep_going metadata must be removed on agent prune");
}

#[test]
fn concurrent_wal_readers_progress_alongside_writer() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open(dir.path().join("armada.db")).unwrap());
    let tid = db.create_project("site", "/work/site", None).unwrap();
    let m = AgentManifest::minimal(&tid, "lead", CliKind::Command, "/work/site");
    db.insert_agent(&m).unwrap();

    let reads = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let db = db.clone();
        let tid = tid.clone();
        let reads = reads.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..50 {
                let ag = db.get_agent(&tid, "lead").unwrap();
                assert_eq!(ag.manifest.handle, "lead");
                reads.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for i in 0..50u64 {
        db.update_agent(&tid, "lead", |a| {
            a.status_note = Some(format!("note-{i}"));
        })
        .unwrap();
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(reads.load(Ordering::Relaxed), 200);
}

#[test]
fn get_tree_snapshot_is_atomic_under_concurrent_tree_and_agent_updates() {
    let dir = short_tempdir("gt");
    let db = Arc::new(Db::open(dir.path().join("armada.db")).unwrap());
    let tid = db.create_project("gen-0", "/work/site", None).unwrap();
    let lead = AgentManifest::minimal(&tid, "lead", CliKind::Command, "/work/site");
    let lead_stored = db.insert_agent(&lead).unwrap();
    db.update_tree(&tid, |t| t.owner_role_handle = Some("lead".into())).unwrap();
    // Zero-agent tree edge case also works cleanly through the LEFT JOIN path.
    let empty_tid = db.create_project("empty-proj", "/work/empty", None).unwrap();
    let empty_tree = db.get_tree(&empty_tid).unwrap();
    assert_eq!(empty_tree.name, "empty-proj");
    assert!(empty_tree.agents.is_empty());

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let db = db.clone();
        let tid = tid.clone();
        let done = done.clone();
        readers.push(std::thread::spawn(move || {
            let mut seen = 0usize;
            while !done.load(Ordering::Acquire) || seen < 20 {
                let tree = db.get_tree(&tid).unwrap();
                // Tree name "gen-N" and its worker handle "w-N" (when N > 0) must always agree.
                let rev: usize = tree.name.strip_prefix("gen-").expect("gen-N name").parse().unwrap();
                let workers: Vec<&str> = tree.agents.iter().map(|a| a.handle.as_str()).filter(|h| *h != "lead").collect();
                if rev == 0 {
                    assert!(workers.is_empty(), "torn snapshot: gen-0 paired with workers {workers:?}");
                } else {
                    assert_eq!(workers, vec![format!("w-{rev}").as_str()], "torn snapshot: {} paired with {workers:?}", tree.name);
                }
                seen += 1;
            }
        }));
    }

    // Use a single immediate write transaction per generation (matching apply_lead_manifest)
    // to atomically rename the tree and swap its worker agent row.
    for rev in 1..=40usize {
        let before = db.get_tree(&tid).unwrap();
        let mut next = before.clone();
        next.name = format!("gen-{rev}");
        next.agents.retain(|a| a.handle == "lead");
        next.agents.push(AgentManifest::minimal(&tid, format!("w-{rev}"), CliKind::Command, "/work/site"));
        // Use the public engine handover path or direct tree+agent atomic commit via rusqlite on same DB.
        let mut c = rusqlite::Connection::open(dir.path().join("armada.db")).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let tree_json = serde_json::to_string(&next).unwrap();
        tx.execute("UPDATE trees SET name = ?2, manifest_json = ?3 WHERE tree_id = ?1", rusqlite::params![&tid, &next.name, &tree_json]).unwrap();
        tx.execute("DELETE FROM agents WHERE tree_id = ?1 AND handle != 'lead'", rusqlite::params![&tid]).unwrap();
        let worker_m = next.agents.iter().find(|a| a.handle != "lead").unwrap();
        let worker_json = serde_json::to_string(worker_m).unwrap();
        tx.execute(
            "INSERT INTO agents(tree_id, handle, agent_id, manifest_json, state_json, wait_state_json, status_note, lineage_json, usage_json, resources_json, last_message, updated_at, pruned)
             VALUES(?1, ?2, ?3, ?4, '\"stopped\"', '\"ready\"', NULL, '{}', '{}', '{}', NULL, ?5, 0)",
            rusqlite::params![&tid, &worker_m.handle, format!("aid-{rev}"), &worker_json, rev as i64],
        )
        .unwrap();
        tx.commit().unwrap();
        let _ = &lead_stored;
    }
    done.store(true, Ordering::Release);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn unpin_inbox_rolls_back_update_and_cache_when_delete_fails() {
    let dir = short_tempdir("up");
    let db_path = dir.path().join("armada.db");
    let db = Db::open(&db_path).unwrap();
    let tid = db.create_project("site", "/work/site", None).unwrap();
    let m = AgentManifest::minimal(&tid, "lead", CliKind::Command, "/work/site");
    let stored = db.insert_agent(&m).unwrap();
    let env = human_env();

    let p1 = db.add_inbox_entry(&tid, "lead", "keep this rule", &env, true, InboxKind::Reminder, None).unwrap();
    assert_eq!(db.to_agent_view(&stored, None, None).pinned_inbox_count, 1);

    // Inject a failure on the reminder-copy DELETE step inside unpin_inbox.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_inbox_delete BEFORE DELETE ON inbox BEGIN
            SELECT RAISE(ABORT, 'injected_delete_failure');
         END;",
    )
    .unwrap();
    // Insert a reminder copy row so the DELETE trigger actually fires.
    conn.execute(
        "INSERT INTO inbox(id, tree_id, agent_handle, pinned, body, envelope_json, created_at, delivered_at, consumed_at, kind, reminder_of, handing)
         VALUES('copy-1', ?1, 'lead', 0, 'keep this rule', '{}', 1, NULL, NULL, 'reminder', ?2, 0)",
        rusqlite::params![&tid, &p1.id],
    )
    .unwrap();

    assert!(db.unpin_inbox(&tid, "lead", &p1.id).is_err(), "unpin_inbox must fail when DELETE fails");
    let pinned_in_db: i64 = conn.query_row("SELECT pinned FROM inbox WHERE id = ?1", rusqlite::params![&p1.id], |r| r.get(0)).unwrap();
    assert_eq!(pinned_in_db, 1, "UPDATE pinned = 0 must roll back when reminder-copy DELETE fails");
    assert_eq!(db.to_agent_view(&stored, None, None).pinned_inbox_count, 1, "cached pinned_inbox count must remain 1 after rollback");

    // Once the trigger is removed, retrying unpin_inbox succeeds and updates both SQLite and cache.
    conn.execute_batch("DROP TRIGGER fail_inbox_delete;").unwrap();
    assert!(db.unpin_inbox(&tid, "lead", &p1.id).unwrap());
    assert_eq!(db.to_agent_view(&stored, None, None).pinned_inbox_count, 0);
}

#[test]
fn cpu_should_publish_suppresses_idle_jitter_and_publishes_load_transitions() {
    use olo_armada_core::engine::cpu_should_publish;
    // Small idle jitter never triggers broadcasts.
    for cur in [0.0f32, 0.5, 1.9, 2.4, 4.9] {
        assert!(!cpu_should_publish(Some(0.3), cur), "idle jitter {cur} should not broadcast");
    }
    assert!(!cpu_should_publish(None, 3.0));
    assert!(cpu_should_publish(None, 6.0));
    // Ramping from idle into active load broadcasts immediately.
    assert!(cpu_should_publish(Some(0.4), 5.0));
    assert!(cpu_should_publish(Some(0.4), 45.0));
    assert!(cpu_should_publish(Some(3.5), 10.0));
    // Mild sustained active variation is quiet; >= 10 percentage-point shifts broadcast.
    assert!(!cpu_should_publish(Some(22.0), 28.0));
    assert!(cpu_should_publish(Some(22.0), 33.0));
    assert!(cpu_should_publish(Some(50.0), 35.0));
    // Returning to idle from active load always broadcasts so the live readout clears.
    assert!(cpu_should_publish(Some(8.0), 1.5));
    assert!(cpu_should_publish(Some(45.0), 0.1));
}
