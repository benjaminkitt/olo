use super::*;

// The child created by with_fake_claude.
const BUILDER: &str = "b-1";

fn assist(eng: &ArmadaEngine) {
    let answer = operator(
        eng,
        Request::AgentSetAssist { tree_id: "site".into(), handle: BUILDER.into(), auto_approve: None, keep_going: Some(true), full_permissions: None, keep_going_message: None, account_mcp: None },
    );
    assert!(answer.ok, "{answer:?}");
}

#[test]
fn assist_keeps_the_branch_reported_during_the_edit() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_a_branch(&eng, &dir);
    assert!(start(&eng, BUILDER).ok);
    let caller = harness_caller(&eng);
    eng.hold_clock();
    let e = eng.clone();
    BEFORE_ASSIST.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(move || {
            hooked(&e, &caller, CliKind::Claude, branch_leaves());
            hooked(&e, &caller, CliKind::Claude, branch_begins());
            assert_eq!(e.db.get_agent("site", BUILDER).unwrap().lineage.conversation_id.as_deref(), Some(REPORTED));
        }))
    });
    assist(&eng);
    let after = eng.db.get_agent("site", BUILDER).unwrap();
    assert!(after.manifest.policy.keep_going);
    assert_eq!(after.lineage.conversation_id.as_deref(), Some(REPORTED));
}

#[test]
fn launch_keeps_assist_changes_made_while_starting() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    eng.start_hold.hold(("site".into(), BUILDER.into()));
    std::thread::scope(|scope| {
        let held = Release(&eng.start_hold);
        let new = scope.spawn(|| start(&eng, BUILDER));
        assert!(eng.start_hold.reached(60));
        assist(&eng);
        eng.db.update_agent("site", BUILDER, |a| a.manifest.flags.push("--verbose".into())).unwrap();
        drop(held);
        assert!(new.join().unwrap().ok);
    });
    let saved = eng.db.get_agent("site", BUILDER).unwrap();
    assert!(saved.manifest.policy.keep_going);
    assert_eq!(saved.manifest.flags, ["--verbose"]);
    assert!(saved.lineage.started_with.unwrap().entry_changed);
}

#[test]
fn job_lookup_distinguishes_database_failure_from_absence() {
    let (eng, _dir) = test_engine();
    let job = olo_armada_proto::job_handle("test");
    let code = || eng.pty_target(&CallerContext::operator(), "t", &job).err().unwrap().0;
    assert_eq!(code(), "no_job");
    let db = rusqlite::Connection::open(eng.db.path()).unwrap();
    db.execute("INSERT INTO jobs(job_id, tree_id, record_json, updated_at) VALUES ('test', 't', '{}', 0)", []).unwrap();
    assert_eq!(code(), "db_error", "a damaged job was reported as missing");
    db.execute_batch("ALTER TABLE jobs RENAME TO unavailable").unwrap();
    assert!(eng.db.get_job("test").is_err());
    assert_eq!(code(), "db_error");
}

#[test]
fn failed_agent_forwarder_still_delivers_output_and_keeps_jobs_private() {
    let (eng, _dir) = test_engine();
    let pushes = eng.subscribe_push();
    FAIL_FORWARDER.set(true);
    let tx = eng.pty_forwarder("adopted");
    for handle in [olo_armada_proto::job_handle("check"), "kim".into()] {
        tx.send(PtyEvent::Output { tree_id: "t".into(), handle, pty_id: new_id(), seq: 1, bytes: b"result".to_vec() }).unwrap();
    }
    let push = pushes.recv_timeout(REACHED_WITHIN).unwrap();
    assert!(matches!(push, ServerPush::PtyOutput { handle, bytes, .. } if handle == "kim" && bytes == b"result"));
}

#[test]
fn stop_and_exit_release_the_quota_helper_files() {
    let mut left = vec![];
    for end in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
        assert!(start(&eng, BUILDER).ok);
        let sess = eng.ptys.get("site", BUILDER).unwrap();
        let agent = eng.db.get_agent("site", BUILDER).unwrap();
        let binding = Arc::new(status::Binding {
            agent: agent.agent_id,
            spawn: sess.run,
            program: CliKind::Claude,
            process: Default::default(),
            executable: std::fs::File::open(dir.join("fake-claude")).unwrap(),
            helper: std::fs::File::open(dir.join("fake-claude")).unwrap(),
            account: "kim".into(),
            generation: 1,
            sign_in: 1,
            bucket: "account".into(),
            trusted: None,
            decisions: None,
        });
        let weak = Arc::downgrade(&binding);
        eng.with_run(&("site".into(), BUILDER.into()), |m| m.status = Some(binding));
        if end {
            ends_by_itself(&eng);
            until("exit", 30, &|| matches!(state_of(&eng), AgentState::Exited { .. }));
        } else {
            stop(&eng, BUILDER);
        }
        left.push(weak.upgrade().is_some());
    }
    assert_eq!(left, [false, false]);
}

#[test]
fn a_restart_without_a_brief_drops_the_previous_brief() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    eng.db.update_agent("site", BUILDER, |a| a.manifest.brief_text = Some("Check the file.".into())).unwrap();
    let key = ("site".into(), BUILDER.into());
    eng.look_hold.hold(key.clone());
    let _held = Release(&eng.look_hold);
    assert!(start(&eng, BUILDER).ok);
    assert!(eng.look_hold.reached(60));
    stop(&eng, BUILDER);
    eng.db.update_agent("site", BUILDER, |a| a.manifest.brief_text = None).unwrap();
    assert!(start(&eng, BUILDER).ok);
    assert!(!eng.pending_briefs.lock().unwrap().contains_key(&key));
}

#[test]
fn a_late_session_start_cannot_wake_or_take_reminders_from_another_run() {
    let mut changes = vec![];
    for cli in [CliKind::Claude, CliKind::Codex] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let script = probed("echo 'codex-cli 0.174.0'; exit 0", "exec cat");
        with_fake_claude(&eng, &dir, &script, Default::default(), vec![]);
        eng.agy_auth.override_cli(cli, dir.join("fake-claude"));
        eng.db.update_agent("site", BUILDER, |a| a.manifest.cli = cli).unwrap();
        let key = ("site".into(), BUILDER.into());
        eng.look_hold.hold(key.clone());
        let _held = Release(&eng.look_hold);
        assert!(start(&eng, BUILDER).ok);
        let caller = agent_caller(&eng, "site", BUILDER);
        let (pause, hit, resume) = pause();
        std::thread::scope(|scope| {
            let late = {
                let eng = &*eng;
                scope.spawn(move || {
                    follow::AFTER_REPORT_PROBE.with(|h| *h.borrow_mut() = Some(pause));
                    let source = if cli == CliKind::Codex { "compact" } else { "startup" };
                    hooked(eng, &caller, cli, serde_json::json!({"hook_event_name":"SessionStart","session_id":REPORTED,"source":source}));
                })
            };
            hit.recv_timeout(REACHED_WITHIN).unwrap();
            stop(&eng, BUILDER);
            assert!(start(&eng, BUILDER).ok);
            if cli == CliKind::Codex {
                eng.db.add_inbox_entry("site", BUILDER, "Check the build.", &sam(), true, InboxKind::Reminder, Some(olo_armada_proto::DeliveryRoad::Typed)).unwrap();
                eng.compacted(&eng.db.get_agent("site", BUILDER).unwrap(), "hook");
                assert_eq!(eng.db.list_undelivered_inbox("site", BUILDER).unwrap().len(), 1);
            }
            assert!(!eng.with_run(&key, |m| m.at_rest));
            resume.send(()).unwrap();
            late.join().unwrap();
        });
        changes.push((cli, eng.with_run(&key, |m| m.at_rest), eng.db.list_undelivered_inbox("site", BUILDER).unwrap().len()));
    }
    assert_eq!(changes, [(CliKind::Claude, false, 0), (CliKind::Codex, false, 1)]);
}

#[test]
fn the_watch_retries_a_failed_write_before_announcing_working() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    eng.db
        .update_agent("site", BUILDER, |a| {
            a.manifest.cli = CliKind::Command;
            a.manifest.flags = vec!["/bin/cat".into()];
        })
        .unwrap();
    let key = ("site".into(), BUILDER.into());
    eng.walk_hold.hold(key.clone());
    let walked = Release(&eng.walk_hold);
    assert!(start(&eng, BUILDER).ok);
    assert!(eng.walk_hold.reached(60));
    refuse_saves(&eng);
    eng.look_hold.hold(key.clone());
    let looked = Release(&eng.look_hold);
    drop(walked);
    assert!(eng.look_hold.reached(60));
    let before = state_of(&eng);
    let said = events_of(&eng, EventKind::StateChanged);
    allow_saves(eng.db.path());
    eng.walk_hold.hold(key);
    let retried = Release(&eng.walk_hold);
    drop(looked);
    assert!(eng.walk_hold.reached(60));
    eng.look_hold.hold(("site".into(), BUILDER.into()));
    let _held = Release(&eng.look_hold);
    drop(retried);
    assert!(eng.look_hold.reached(60));
    assert_eq!(before, AgentState::Starting);
    assert_eq!(state_of(&eng), AgentState::Working);
    assert_eq!(events_of(&eng, EventKind::StateChanged).len(), 1);
    assert!(said.is_empty(), "{said:?}");
}

#[test]
fn the_watch_waits_for_the_start_to_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    eng.db
        .update_agent("site", BUILDER, |a| {
            a.manifest.cli = CliKind::Command;
            a.manifest.flags = vec!["/bin/cat".into()];
            a.state = AgentState::Idle;
        })
        .unwrap();
    let key = ("site".into(), BUILDER.into());
    eng.walk_hold.hold(key.clone());
    eng.start_hold.hold(key.clone());
    std::thread::scope(|scope| {
        let held = Release(&eng.start_hold);
        let walked = Release(&eng.walk_hold);
        let new = scope.spawn(|| start(&eng, BUILDER));
        assert!(eng.start_hold.reached(60));
        assert!(eng.walk_hold.reached(60));
        eng.look_hold.hold(key.clone());
        let _looked = Release(&eng.look_hold);
        drop(walked);
        assert!(eng.look_hold.reached(60));
        let before = state_of(&eng);
        drop(held);
        assert!(new.join().unwrap().ok);
        assert_eq!(before, AgentState::Idle);
    });
}

#[test]
fn the_last_terminal_exit_is_reported_after_one_interrupted_read() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    assert!(start(&eng, BUILDER).ok);
    let live = hold_look(&eng);
    ends_by_itself(&eng);
    let exited = next_look(&eng, live);
    // Fail SQLite's first read by the watcher of the ended terminal.
    // There is no other agent to wake the monitor.
    let (interrupted, read) = std::sync::mpsc::channel();
    let mut interrupt = Some(interrupted);
    eng.db.with_conn(|c| {
        c.progress_handler(
            1,
            Some(move || {
                if std::thread::current().name() == Some("armada-watch")
                    && let Some(tx) = interrupt.take()
                {
                    let _ = tx.send(());
                    return true;
                }
                false
            }),
        )
        .unwrap()
    });
    drop(exited);
    read.recv_timeout(REACHED_WITHIN).expect("the watcher read the ended terminal's agent");
    eng.db.with_conn(|c| c.progress_handler(0, None::<fn() -> bool>).unwrap());
    until("the watcher settled after the last exit", 60, &|| eng.monitor_at_rest.load(Ordering::Relaxed));
    assert!(matches!(state_of(&eng), AgentState::Exited { .. }), "the last exit was lost on a failed read");
    assert_eq!(events_of(&eng, EventKind::AgentExited).len(), 1);
}

#[test]
fn an_effort_change_cannot_type_into_a_replacement_terminal() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    assert!(start(&eng, BUILDER).ok);
    let original = eng.ptys.get("site", BUILDER).unwrap();
    let before = eng.db.get_agent("site", BUILDER).unwrap().manifest.effort;
    let other = eng.clone();
    BEFORE_ASSIST.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(move || {
            stop(&other, BUILDER);
            assert!(start(&other, BUILDER).ok);
        }));
    });
    let answer = operator(&eng, Request::VerbSetEffort { tree_id: "site".into(), handle: BUILDER.into(), effort: Effort::High });
    let replacement = eng.ptys.get("site", BUILDER).unwrap();
    assert_ne!(original.pty_id, replacement.pty_id);
    replacement.write_input(b"new terminal\r".to_vec()).unwrap();
    until("the replacement echoed input", 60, &|| replacement.active_screen_text().contains("new terminal"));
    assert!(!replacement.active_screen_text().contains("/effort"), "the replacement got the earlier request");
    assert_eq!(answer.error_code.as_deref(), Some("agent_changed"));
    assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().manifest.effort, before);
    let fresh = operator(&eng, Request::VerbSetEffort { tree_id: "site".into(), handle: BUILDER.into(), effort: Effort::High });
    assert!(fresh.ok, "{fresh:?}");
    until("the current terminal received the fresh effort request", 60, &|| replacement.active_screen_text().contains("/effort high"));
    assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().manifest.effort, Some(Effort::High));
}

#[test]
fn a_saved_exit_never_names_the_replacement_terminal() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    let key = ("site".into(), BUILDER.into());
    assert!(start(&eng, BUILDER).ok);
    eng.exit_view_hold.hold(key);
    let held = Release(&eng.exit_view_hold);
    ends_by_itself(&eng);
    assert!(eng.exit_view_hold.reached(60));
    let started = start(&eng, BUILDER);
    assert!(started.ok, "{started:?}");
    let expected = eng.ptys.get("site", BUILDER).unwrap().pty_id.clone();
    let pushes = eng.subscribe_push();
    let tells = eng.hold_end_tells();
    drop(held);
    until("the old exit completed", 30, &|| tells.under_way() == 0);
    assert!(!matches!(state_of(&eng), AgentState::Exited { .. }));
    assert!(!pushes.try_iter().any(|p| matches!(p, ServerPush::AgentUpdated(view) if view.pty_id.as_deref() == Some(expected.as_str()) && matches!(view.state, AgentState::Exited { .. }))));
}

#[test]
fn held_end_stays_with_its_terminal() {
    replace_before_final_words(false);
}

#[test]
fn correction_stays_with_its_terminal() {
    replace_before_final_words(true);
}

fn replace_before_final_words(correction: bool) {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
    let key = ("site".into(), BUILDER.into());
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    show(&work, 0, CLAUDE_IDLE);
    assert!(start(&eng, BUILDER).ok);
    until("ready", 30, &|| state_of(&eng) == AgentState::Idle);
    eng.hold_clock();
    eng.stage2_hold.hold(key.clone());
    let first = Release(&eng.stage2_hold);
    eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
    assert!(eng.stage2_hold.reached(60));
    eng.look_hold.hold(key.clone());
    let held = Release(&eng.look_hold);
    drop(first);
    assert!(eng.look_hold.reached(60));
    assert_eq!(state_of(&eng), AgentState::Idle);

    // Stop once the watch has held the end, or after it has given up on the
    // transcript and is waiting to correct the event it sent from the screen.
    let pending = if correction {
        eng.turn_clock(4000);
        eng.walk_hold.hold(key.clone());
        let second = Release(&eng.walk_hold);
        drop(held);
        assert!(eng.walk_hold.reached(60));
        eng.look_hold.hold(key.clone());
        let pending = Release(&eng.look_hold);
        drop(second);
        assert!(eng.look_hold.reached(60));
        pending
    } else {
        held
    };
    let before = events_of(&eng, EventKind::AgentIdle).len();
    stop(&eng, BUILDER);
    assert!(start(&eng, BUILDER).ok);
    if correction {
        let entry = serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Replacement."}]}});
        let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        std::fs::write(&path, format!("{entry}\n")).unwrap();
    }
    drop(pending);
    until("ready", 30, &|| state_of(&eng) == AgentState::Idle);
    eng.walk_hold.hold(key.clone());
    let hold = Release(&eng.walk_hold);
    assert!(eng.walk_hold.reached(60));
    eng.look_hold.hold(key);
    let _held = Release(&eng.look_hold);
    drop(hold);
    assert!(eng.look_hold.reached(60));
    let new = events_of(&eng, EventKind::AgentIdle).into_iter().skip(before).map(|e| (e.last_message, e.payload["corrects"].clone())).collect::<Vec<_>>();
    assert_eq!(new.len(), 1, "{new:?}");
}

fn key() -> (String, String) {
    ("site".into(), BUILDER.into())
}

fn edit_before_spawn(eng: &ArmadaEngine, full_permissions: Option<bool>, account_mcp: Option<bool>) -> RpcReply {
    eng.folder_hold.hold(key());
    std::thread::scope(|scope| {
        let held = Release(&eng.folder_hold);
        let launch = scope.spawn(|| start(eng, BUILDER));
        assert!(eng.folder_hold.reached(60));
        assert!(eng.ptys.get("site", BUILDER).is_none());
        let edit =
            operator(eng, Request::AgentSetAssist { tree_id: "site".into(), handle: BUILDER.into(), auto_approve: None, keep_going: None, full_permissions, keep_going_message: None, account_mcp });
        assert!(edit.ok, "{edit:?}");
        drop(held);
        launch.join().unwrap()
    })
}

#[test]
fn revoking_full_permissions_before_spawn_retires_the_prepared_command() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    eng.db.update_agent("site", BUILDER, |a| a.manifest.policy.full_permissions = true).unwrap();
    let launch = edit_before_spawn(&eng, Some(false), None);
    let saved = eng.db.get_agent("site", BUILDER).unwrap();
    assert!(!saved.manifest.policy.full_permissions);
    assert_eq!((launch.error_code.as_deref(), eng.ptys.get("site", BUILDER).is_some()), (Some("agent_changed"), false));
    assert!(events_of(&eng, EventKind::AgentStarted).is_empty());
    assert!(start(&eng, BUILDER).ok);
}

#[test]
fn changing_account_mcp_before_spawn_marks_the_next_start_pending() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    with_fake_claude(&eng, &dir, "exec cat", Default::default(), vec![]);
    let launch = edit_before_spawn(&eng, None, Some(true));
    assert!(launch.ok, "{launch:?}");
    let saved = eng.db.get_agent("site", BUILDER).unwrap();
    assert!(saved.manifest.policy.account_mcp);
    assert!(eng.view_of(&saved).restart_pending);
    stop(&eng, BUILDER);
    assert!(start(&eng, BUILDER).ok);
    assert!(!eng.view_of(&eng.db.get_agent("site", BUILDER).unwrap()).restart_pending);
}

fn hold_look(eng: &ArmadaEngine) -> Release<'_> {
    eng.look_hold.hold(key());
    let held = Release(&eng.look_hold);
    assert!(eng.look_hold.reached(60));
    held
}

// Move through the second barrier before arming the first one again.
fn next_look<'a>(eng: &'a ArmadaEngine, held: Release<'_>) -> Release<'a> {
    eng.walk_hold.hold(key());
    let walking = Release(&eng.walk_hold);
    drop(held);
    assert!(eng.walk_hold.reached(60));
    eng.look_hold.hold(key());
    let next = Release(&eng.look_hold);
    drop(walking);
    assert!(eng.look_hold.reached(60));
    next
}

// Let the watcher read the answer once with writes refused. Give it two
// more passes over the unchanged record to catch a missing or duplicate event.
fn retry_answer(eng: &Arc<ArmadaEngine>, append: impl FnOnce(), words: &str, corrects: Option<u64>) {
    let held = hold_look(eng);
    let before = events_of(eng, EventKind::AgentIdle).len();
    let saved = || eng.db.get_agent("site", BUILDER).unwrap();
    let steps = saved().lineage.step_count;
    refuse_saves(eng);
    append();
    let retry = next_look(eng, held);
    assert_eq!(events_of(eng, EventKind::AgentIdle).len(), before);
    assert_eq!(saved().lineage.step_count, steps);
    allow_saves(eng.db.path());
    let _done = next_look(eng, next_look(eng, retry));
    let ends = events_of(eng, EventKind::AgentIdle);
    let new = ends[before..].iter().map(|e| (e.last_message.as_deref(), e.payload["corrects"].as_u64())).collect::<Vec<_>>();
    assert_eq!(new, [(Some(words), corrects)]);
    assert_eq!(saved().lineage.step_count, steps + u64::from(corrects.is_none()));
    assert_eq!(saved().last_message.as_deref(), Some(words));
}

#[test]
fn a_codex_turn_between_idle_looks_survives_a_refused_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (_, record) = codex_at_its_prompt(&eng, &dir);
    tell(&record, &a_turn("t1", "First answer."));
    until("first answer", 60, &|| words_told(&eng) == ["First answer."]);
    retry_answer(&eng, || tell(&record, &a_turn("t2", "Second answer.")), "Second answer.", None);
}

#[test]
fn a_held_approval_write_does_not_stop_the_monitor_heartbeat() {
    monitor_during_approval_write(true);
}

#[test]
fn a_held_approval_write_does_not_keep_an_idle_monitor_awake() {
    monitor_during_approval_write(false);
}

fn monitor_during_approval_write(active: bool) {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let policy = olo_armada_proto::AgentPolicy { auto_approve: true, auto_approve_after_secs: 0, ..Default::default() };
    let work = with_fake_claude(&eng, &dir, SHOWS, policy, vec![]);
    until("the monitor to rest", 30, &|| eng.monitor_at_rest.load(Ordering::Relaxed));
    if active {
        show(&work, 0, CLAUDE_IDLE);
        assert!(start(&eng, BUILDER).ok);
        until("Claude prompt", 30, &|| state_of(&eng) == AgentState::Idle);
    }
    for command in ["pwd", "ls"] {
        let ask = serde_json::json!({"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":command}});
        assert!(hook(&eng, ask).is_some());
    }
    assert_eq!(events_of(&eng, EventKind::ApprovalResolved).len(), 1);
    let moved = eng.db.with_conn(|_| {
        // Hold the writer across the batch, as during a stalled commit.
        // With no live terminal the monitor should flush even a fresh batch.
        if active {
            let mut windows = eng.auto_allowed.lock().unwrap();
            let window = windows.get_mut(&key()).unwrap();
            window.since = window.since.checked_sub(hooks::ALLOWED_WINDOW).unwrap();
            wake_monitor(&eng);
        } else {
            eng.ptys.wake_watchers();
        }
        let by = Instant::now() + Duration::from_secs(5);
        let mut consumed = None;
        while Instant::now() < by {
            if !eng.auto_allowed.lock().unwrap().contains_key(&key()) {
                let tick = eng.monitor_heartbeat_ms.load(Ordering::Relaxed);
                if active && tick != *consumed.get_or_insert(tick) || !active && eng.monitor_at_rest.load(Ordering::Relaxed) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    });
    assert!(moved, "the monitor stalled behind the approval writer (live agent: {active})");
    until("the deferred approval", 30, &|| events_of(&eng, EventKind::ApprovalResolved).len() >= 2);
    let events = events_of(&eng, EventKind::ApprovalResolved);
    assert_eq!(events.len(), 2);
    assert!(events[0].summary.contains("pwd") && events[1].summary.contains("ls"));
}

#[test]
fn watching_a_second_agent_continues_while_a_codex_record_is_held() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (_, record) = codex_at_its_prompt(&eng, &dir);
    let other = dir.join("other");
    std::fs::create_dir(&other).unwrap();
    neighbour(&eng, CliKind::Codex, &other);
    show(&other, 0, CODEX_AT_REST);
    assert!(start(&eng, "fork-one").ok);
    let state = || eng.db.get_agent("site", "fork-one").unwrap().state;
    until("the second agent's prompt", 30, &|| state() == AgentState::Idle);
    // Pause b-1 at the transcript read. Only the other terminal redraws.
    eng.record_hold.hold(key());
    let held = Release(&eng.record_hold);
    tell(&record, &a_turn("one", "First answer."));
    assert!(eng.record_hold.reached(30));
    show(&other, 1, CODEX_WORKING);
    eng.look_hold.hold(("site".into(), "fork-one".into()));
    let looking = Release(&eng.look_hold);
    assert!(eng.look_hold.reached(10), "the blocked read held up another terminal");
    drop(looking);
    until("the second agent can work during a blocked read", 30, &|| state() == AgentState::Working);
    drop(held);
    until("the original agent's answer", 30, &|| words_told(&eng) == ["First answer."]);
}

#[test]
fn stopping_codex_returns_an_unsubmitted_handover_to_the_queue() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let _ = codex_at_its_prompt(&eng, &dir);
    let held = hold_look(&eng);
    let handover = queue_handover(&eng, "site", BUILDER);
    let claimed = eng.db.take_kept("site", BUILDER, olo_armada_proto::DeliveryRoad::Typed, |_| true).unwrap();
    assert_eq!(claimed.len(), 1);
    let session = eng.ptys.get("site", BUILDER).unwrap();
    let agent = eng.db.get_agent("site", BUILDER).unwrap();
    let draft = crate::engine::deliver::CodexSubmission::Draft { ids: vec![handover.clone()], field: [1; 32], input: [2; 32], supervised: false, rules: false };
    eng.take_up_submissions([(session.pty_id.clone(), (agent.agent_id, session.run, draft))].into());
    assert!(eng.codex_submissions().contains_key(&session.pty_id));
    stop(&eng, BUILDER);
    drop(held);
    assert_eq!(waiting_handover(&eng), Some(handover));
}

#[test]
fn a_codex_answer_from_working_survives_a_refused_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (_, record) = codex_at_its_prompt(&eng, &dir);
    tell(&record, &a_turn("t1", "First answer."));
    until("first answer", 60, &|| words_told(&eng) == ["First answer."]);
    let turn = a_turn("t2", "Second answer.");
    tell(&record, &turn[..1]);
    until("second turn in progress", 60, &|| state_of(&eng) == AgentState::Working);
    retry_answer(&eng, || tell(&record, &turn[1..]), "Second answer.", None);
}

#[test]
fn a_codex_correction_survives_a_refused_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (record, seq) = codex_screen_answer(&eng, &dir);
    retry_answer(&eng, || tell(&record, &a_turn("t1", "Late answer.")[1..]), "Late answer.", Some(seq));
}

#[test]
fn an_antigravity_first_answer_excludes_the_account_prompt_and_mode_notice() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Antigravity, dir.join("fake-claude"));
    eng.db.update_agent("site", BUILDER, |agent| agent.manifest.cli = CliKind::Antigravity).unwrap();
    show(&work, 0, AGY_AT_REST);
    let started = start(&eng, BUILDER);
    assert!(started.ok, "{started:?}");
    until("Antigravity prompt", 60, &|| state_of(&eng) == AgentState::Idle);
    show(&work, 1, AGY_WORKING);
    until("first turn", 60, &|| state_of(&eng) == AgentState::Working);
    let answered = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../agent-screen/tests/fixtures/agy-1.5.26-auto-notice-at-prompt.txt")).unwrap();
    show(&work, 2, &answered);
    until("first idle event with an answer", 60, &|| !words_told(&eng).is_empty());
    assert_eq!(words_told(&eng), ["ok"]);
    let Some(ResponseData::Last(last)) = operator(&eng, Request::Last { tree_id: "site".into(), handle: BUILDER.into() }).data else { panic!("oa last did not answer") };
    assert_eq!((last.words_from.as_deref(), last.words.as_deref()), (Some("screen"), Some("ok")));

    show(&work, 3, AGY_WORKING);
    until("next turn", 60, &|| state_of(&eng) == AgentState::Working);
    let prompt = AGY_AT_REST.replace("\n>\n", "\n> An unsent draft\n");
    show(&work, 4, &format!("● First line.\n> A quoted line.\n\nLast line.\n{prompt}"));
    until("next answer", 60, &|| words_told(&eng).len() > 1);
    assert_eq!(words_told(&eng), ["ok", "● First line.\n> A quoted line.\nLast line."]);
}

/// Antigravity can finish an answer between two idle screens before it
/// creates a conversation record. A redraw and a draft must stay quiet.
#[test]
fn antigravitys_screen_reports_a_fast_reply_before_its_record_exists() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Antigravity, dir.join("fake-claude"));
    eng.db.update_agent("site", BUILDER, |a| a.manifest.cli = CliKind::Antigravity).unwrap();
    let draw = |n: usize, request: &str, answer: &str, draft: &str| {
        let field = AGY_AT_REST.replace("\n>\n", &format!("\n> {draft}\n"));
        show(&work, n, &format!("────────────────────────────────────────\n> {request}\n\n  {answer}\n\n{field}"));
    };
    let input = |text: &str| {
        let request = Request::PtyInput { tree_id: "site".into(), handle: BUILDER.into(), bytes: text.as_bytes().to_vec(), writer: None, seq: 0, typed: true, pty_id: None, keys: Vec::new() };
        assert!(operator(&eng, request).ok);
    };
    draw(0, "Old question", "Old reply", "");
    assert!(start(&eng, BUILDER).ok);
    until("first prompt", 60, &|| state_of(&eng) == AgentState::Idle);
    let mut held = hold_look(&eng);
    let before = words_told(&eng);
    input("Review fee");
    draw(1, "Old question", "Old reply", "Review fee");
    until("draft", 60, &|| visible(&eng, "> Review fee"));
    held = next_look(&eng, held);
    input("\r");
    draw(2, "Old question", "Old reply", "");
    until("empty editor", 60, &|| !visible(&eng, "> Review fee"));
    held = next_look(&eng, held);
    assert_eq!(words_told(&eng), before);
    for (n, question) in [(3, "Review fee"), (4, "Review tax")] {
        if n == 4 {
            input("Review tax\r");
        }
        draw(n, question, "Ready.", "");
        until("answer on screen", 60, &|| visible(&eng, question) && visible(&eng, "Ready."));
        held = next_look(&eng, next_look(&eng, held));
        let words = words_told(&eng);
        assert_eq!(&words[before.len()..], vec!["Ready."; n - 2]);
        let request = Request::Last { tree_id: "site".into(), handle: BUILDER.into() };
        let Some(ResponseData::Last(last)) = operator(&eng, request).data else { panic!("no last answer") };
        assert_eq!((last.words_from.as_deref(), last.words.as_deref()), (Some("screen"), Some("Ready.")));
    }
}

#[test]
fn antigravitys_first_short_turn_can_begin_after_the_startup_checks() {
    for later in [false, true] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, &draws_and_holds(), Default::default(), vec![]);
        eng.agy_auth.override_cli(CliKind::Antigravity, dir.join("fake-claude"));
        let agent = eng.db.update_agent("site", BUILDER, |a| a.manifest.cli = CliKind::Antigravity).unwrap();
        let store = eng.store_of(&agent.manifest);
        show(&work, 0, AGY_AT_REST);
        let started = start(&eng, BUILDER);
        assert!(started.ok, "{started:?}");
        until("first prompt", 60, &|| state_of(&eng) == AgentState::Idle);
        let key = ("site".to_owned(), BUILDER.to_owned());
        eng.look_hold.hold(key.clone());
        let held = Release(&eng.look_hold);
        assert!(eng.look_hold.reached(60));
        if later {
            eng.with_run(&key, |marks| marks.since = marks.since.checked_sub(CONVERSATION_LOOKED_FOR_AT_START).unwrap());
        }
        let terminal = eng.ptys.get("site", BUILDER).unwrap();
        terminal.write_human_input(b"Go\r".to_vec()).unwrap();
        until("first prompt received", 60, &|| std::fs::read(work.join("keys")).is_ok_and(|keys| keys.ends_with(b"Go\r")));
        agy_record(&eng, &dir, &work, REPORTED, false);
        let log = store.agy_log(REPORTED);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "").unwrap();
        append_answer(&log);
        holds(&work, &store.agy().join("presence").join(format!("{REPORTED}.lock")));
        show(&work, 1, &format!("> Go\n\n  Done.\n\n{AGY_AT_REST}"));
        until("reply at the prompt", 60, &|| visible(&eng, "Done."));
        looked(&eng, held);
        looked_at(&eng);
        let read = eng.db.get_agent("site", BUILDER).unwrap();
        assert_eq!((read.lineage.conversation_id.as_deref(), words_told(&eng)), (Some(REPORTED), vec!["Done.".to_owned()]), "after startup: {later}");
    }
}

#[test]
fn an_antigravity_turn_between_idle_looks_survives_a_refused_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let record = resumed_antigravity(&eng, &dir);
    retry_answer(&eng, || append_answer(&record), "Done.", None);
}

fn resumed_antigravity(eng: &Arc<ArmadaEngine>, dir: &Path) -> PathBuf {
    let work = with_fake_claude(eng, dir, SHOWS, Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Antigravity, dir.join("fake-claude"));
    let agent = eng.db.update_agent("site", BUILDER, |a| a.manifest.cli = CliKind::Antigravity).unwrap();
    agy_record(eng, dir, &work, RECORDED, true);
    current(eng, RECORDED);
    show(&work, 0, AGY_AT_REST);
    assert!(start(eng, BUILDER).ok);
    until("prompt", 60, &|| state_of(eng) == AgentState::Idle);
    eng.store_of(&agent.manifest).agy_log(RECORDED)
}

fn append_answer(record: &Path) {
    let mut file = std::fs::OpenOptions::new().append(true).open(record).unwrap();
    std::io::Write::write_all(&mut file, b"{\"type\":\"USER_INPUT\",\"content\":\"Go\"}\n{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Done.\"}\n").unwrap();
}

fn claude_at_rest(eng: &Arc<ArmadaEngine>, dir: &Path) -> PathBuf {
    let work = with_fake_claude(eng, dir, SHOWS, Default::default(), vec![]);
    claude_record(eng, &work, RECORDED);
    current(eng, RECORDED);
    show(&work, 0, CLAUDE_IDLE);
    assert!(start(eng, BUILDER).ok);
    until("prompt", 60, &|| state_of(eng) == AgentState::Idle);
    eng.hold_clock();
    work
}

#[test]
fn a_claude_answer_survives_a_refused_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = claude_at_rest(&eng, &dir);
    let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
    show(&work, 1, THINKING);
    until("working", 60, &|| state_of(&eng) == AgentState::Working);
    retry_answer(
        &eng,
        || {
            show(&work, 2, CLAUDE_IDLE);
            until("prompt drawn", 60, &|| visible(&eng, "Done."));
            let mut file = std::fs::OpenOptions::new().append(true).open(record).unwrap();
            std::io::Write::write_all(&mut file, b"{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"Done.\"}]}}\n")
                .unwrap();
        },
        "Done.",
        None,
    );
}

const THINKING: &str = "✶ Thinking… (1s · esc to interrupt)\r\n\r\n────────────────────────────────────────\r\n❯ \r\n────────────────────────────────────────\r\n";

fn visible(eng: &ArmadaEngine, text: &str) -> bool {
    eng.ptys.get("site", BUILDER).unwrap().active_screen_text().contains(text)
}

fn pi_with_a_record(eng: &Arc<ArmadaEngine>, dir: &Path) -> (PathBuf, PathBuf) {
    let work = with_fake_claude(eng, dir, SHOWS, Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Pi, dir.join("fake-claude"));
    let records = dir.join("pi-records");
    std::fs::create_dir(&records).unwrap();
    eng.db
        .update_agent("site", BUILDER, |a| {
            a.manifest.cli = CliKind::Pi;
            a.manifest.env.insert("PI_CODING_AGENT_SESSION_DIR".into(), records.to_string_lossy().into_owned());
        })
        .unwrap();
    let session = serde_json::json!({"type":"session","id":RECORDED,"cwd":work});
    let path = records.join(format!("2026-12-23_{RECORDED}.jsonl"));
    std::fs::write(&path, format!("{session}\n")).unwrap();
    current(eng, RECORDED);
    (work, path)
}

#[test]
fn a_message_cannot_answer_pis_project_trust_question() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, _) = pi_with_a_record(&eng, &dir);
    assert!(start(&eng, BUILDER).ok);
    let held = hold_look(&eng);
    // The stand-in only records input. Pi 1.10.0 starts with Trust selected.
    let rule = "────────────────────────────────────────";
    let menu = format!(
        "{rule}\n\n Trust project folder?\n /case/project\n\n This allows pi to load .pi settings and resources, install missing project packages, and execute project extensions.\n\n \
         → Trust\n   Trust parent folder (/case)\n   Trust (this session only)\n   Do not trust\n   Do not trust (this session only)\n\n ↑↓ navigate  enter select  escape/ctrl+c cancel\n\n{rule}"
    );
    show(&work, 0, &format!("\x1b[999;1H{menu}"));
    until("Pi's trust choices", 60, &|| visible(&eng, "escape/ctrl+c cancel"));
    // A person's message can arrive before the watcher sees the new menu.
    let receipt = send_to(&eng, BUILDER, "Check the price.");
    assert_eq!(receipt.kept_because, Some(olo_armada_proto::KeptBecause::PersonsDialog), "{receipt:?}");
    let held = next_look(&eng, held);
    let AgentState::WaitingQuestion(q) = state_of(&eng) else { panic!("Pi's question was missed: {:?}", state_of(&eng)) };
    assert!(q.dialog.is_some() && q.options.is_empty());
    let typed = ask(&eng, &agent_caller(&eng, "site", "lead"), Request::SendKey { tree_id: "site".into(), handle: BUILDER.into(), key: "enter".into() });
    assert_eq!(typed.error_code.as_deref(), Some("persons_dialog"));
    let pasted = operator(&eng, Request::AnswerQuestion { tree_id: "site".into(), handle: BUILDER.into(), question_id: q.question_id, answer: "No".into() });
    assert_eq!(pasted.error_code.as_deref(), Some("persons_dialog"));
    show(&work, 1, "");
    until("Pi redrawing", 60, &|| !visible(&eng, "Trust"));
    let held = next_look(&eng, held);
    assert!(std::fs::read(work.join("keys")).unwrap().is_empty());
    // A copy above the real editor must not hold the message.
    show(&work, 2, &format!("\x1b[999;1H{menu}\n{rule}\n\n{rule}\n/case/project\n0.0%/64k (auto)   olo-probe"));
    drop(held);
    until("kept message reaches Pi", 60, &|| std::fs::read_to_string(work.join("keys")).unwrap().contains("Check the price."));
}

#[test]
fn a_resumed_pi_keeps_the_first_turn_check_after_a_refused_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, _) = pi_with_a_record(&eng, &dir);
    show(&work, 0, "\x1b[999;1HWorking…");
    check_resume(&eng, &work, "\x1b[999;1H> ", ">", || {});
}

#[test]
fn a_resumed_claude_without_hooks_keeps_the_first_turn_check_after_a_refused_save() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec!["--bare".into()]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    show(&work, 0, THINKING);
    check_resume(&eng, &work, CLAUDE_IDLE, "Done.", || {
        // Later growth cannot prove that this run wrote to the file on its first turn.
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        let mut file = std::fs::OpenOptions::new().append(true).open(record).unwrap();
        std::io::Write::write_all(&mut file, b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Next turn\"}}\n").unwrap();
    });
}

fn check_resume(eng: &Arc<ArmadaEngine>, work: &Path, screen: &str, prompt: &str, after_failure: impl FnOnce()) {
    assert!(start(eng, BUILDER).ok);
    until("working", 60, &|| state_of(eng) == AgentState::Working);
    assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    let held = hold_look(eng);
    refuse_saves(eng);
    show(work, 1, screen);
    until("prompt drawn", 60, &|| visible(eng, prompt));
    let retry = next_look(eng, held);
    assert_eq!(state_of(eng), AgentState::Working);
    assert!(events_of(eng, EventKind::ResumeMismatch).is_empty());
    after_failure();
    allow_saves(eng.db.path());
    let _done = next_look(eng, retry);
    let state = state_of(eng);
    assert!(matches!(&state, AgentState::ResumeMismatch { expected, .. } if expected.starts_with(RECORDED)), "{state:?}");
    assert_eq!(events_of(eng, EventKind::ResumeMismatch).len(), 1);
    assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
}

#[test]
fn saving_a_held_end_preserves_a_concurrent_pause_or_drain() {
    for pause_only in [true, false] {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let first = hold_look(&eng);
        let ends = || events_of(&eng, EventKind::AgentIdle).len();
        let before = ends();
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
        let held_end = next_look(&eng, first);
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert_eq!(ends(), before);
        show(&work, 1, THINKING);
        until("working screen", 60, &|| visible(&eng, "Thinking"));
        eng.post_scrape_hold.hold(key());
        let scraped = Release(&eng.post_scrape_hold);
        drop(held_end);
        assert!(eng.post_scrape_hold.reached(60));
        let selector = TargetSelector { tree_id: "site".into(), handles: vec![BUILDER.into()], ..Default::default() };
        // Queue the notice. The fake terminal cannot acknowledge a paste
        // while the engine clock is held for the pending answer.
        eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
        eng.tree_drain(&CallerContext::operator(), selector, pause_only, 60, None).unwrap();
        let paused = state_of(&eng);
        assert!(matches!(paused, AgentState::Paused { .. } | AgentState::Draining { .. }));
        eng.look_hold.hold(key());
        let _after = Release(&eng.look_hold);
        drop(scraped);
        assert!(eng.look_hold.reached(60));
        assert_eq!(ends(), before + 1);
        assert_eq!(state_of(&eng), paused);
    }
}

#[test]
fn an_immediate_exit_after_a_codex_wait_is_saved_and_announced() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, &probed("exit 2", "exit 1"), Default::default(), vec![]);
    eng.agy_auth.override_cli(CliKind::Codex, dir.join("fake-claude"));
    let agent = eng.db.update_agent("site", BUILDER, |a| a.manifest.cli = CliKind::Codex).unwrap();
    rollout(&eng.store_of(&agent.manifest).codex_sessions(), 22, RECORDED, serde_json::json!({"id":RECORDED,"cwd":work}));
    current(&eng, RECORDED);
    eng.hold_clock();
    eng.codex_server_hold_ms.store(3000, Ordering::Relaxed);
    eng.runs_ended.lock().unwrap().insert(agent.agent_id.clone(), eng.clock_at());
    assert_eq!(state_of(&eng), AgentState::Stopped);
    eng.start_hold.hold(key());
    let start_gate = Release(&eng.start_hold);
    eng.look_hold.hold(key());
    let watch = Release(&eng.look_hold);
    let waiting = start(&eng, BUILDER);
    assert!(matches!(waiting.data, Some(ResponseData::Agent(ref view)) if view.start_waits.is_some()), "{waiting:?}");
    eng.turn_clock(3100);
    assert!(eng.start_hold.reached(60));
    assert!(eng.look_hold.reached(60));
    let session = eng.ptys.get("site", BUILDER).unwrap();
    until("the new terminal ended", 60, &|| !session.is_alive());
    assert_eq!(session.exit_code(), Some(1));
    drop(start_gate);
    // Wait for the delayed start to give up its hold before the watcher can save the exit.
    drop(eng.hold_run_queued("site", BUILDER, RunWork::Start));
    assert_eq!(state_of(&eng), AgentState::Starting);
    drop(watch);
    until("exit announced", 60, &|| !events_of(&eng, EventKind::AgentExited).is_empty());
    assert_eq!(state_of(&eng), AgentState::Exited { code: 1 });
    let exits = events_of(&eng, EventKind::AgentExited);
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0].payload["code"], 1);
}

fn codex_screen_answer(eng: &Arc<ArmadaEngine>, dir: &Path) -> (PathBuf, u64) {
    let (work, record) = codex_at_its_prompt(eng, dir);
    eng.hold_clock();
    show(&work, 1, CODEX_WORKING);
    until("working", 60, &|| state_of(eng) == AgentState::Working);
    let before = events_of(eng, EventKind::AgentIdle).len();
    show(&work, 2, CODEX_AT_REST);
    until("prompt drawn", 60, &|| eng.ptys.get("site", BUILDER).unwrap().active_screen_text().contains("Ask Codex to do anything"));
    looked_at(eng);
    eng.turn_clock(3100);
    until("screen end", 60, &|| events_of(eng, EventKind::AgentIdle).len() > before);
    let seq = events_of(eng, EventKind::AgentIdle)[before].seq;
    (record, seq)
}

fn unproven(eng: &Arc<ArmadaEngine>) -> usize {
    events_of(eng, EventKind::DaemonNotice).iter().filter(|e| e.payload["resume_unproven"] == true).count()
}

fn check_held_turn(state: AgentState, acked: AgentState) {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let record = resumed_antigravity(&eng, &dir);
    let mut held = hold_look(&eng);
    let saved = eng.db.update_agent("site", BUILDER, |a| a.state = state).unwrap();
    assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    append_answer(&record);
    for _ in 0..3 {
        held = next_look(&eng, held);
    }
    let now = eng.db.get_agent("site", BUILDER).unwrap();
    assert_eq!(unproven(&eng), 1);
    assert_eq!(now.state, acked);
    assert_eq!(now.lineage.step_count, saved.lineage.step_count + 1);
    assert_eq!(now.last_message.as_deref(), Some("Done."));
    assert!(eng.with_run(&key(), |m| m.turn_end_told));
    assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));

    // Leave the resume message queued. The prompt still shows the same turn.
    let idle = || events_of(&eng, EventKind::AgentIdle).len();
    let before = idle();
    eng.hold_clock();
    eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
    eng.tree_restore(&CallerContext::operator(), target(), Default::default(), None, None).unwrap();
    let after = next_look(&eng, held);
    let restored = eng.db.get_agent("site", BUILDER).unwrap();
    assert_eq!(restored.lineage.step_count, saved.lineage.step_count + 1);
    assert_eq!(restored.state, AgentState::Idle);
    assert_eq!(restored.last_message, now.last_message);
    assert_eq!(unproven(&eng), 1);
    assert_eq!(idle(), before);

    // A new turn can finish between looks with the same words.
    append_answer(&record);
    let _done = next_look(&eng, after);
    assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().lineage.step_count, saved.lineage.step_count + 2);
    assert_eq!(idle(), before + 1);
}

#[test]
fn a_paused_turn_is_saved_only_once() {
    check_held_turn(AgentState::Paused { acked: false }, AgentState::Paused { acked: true });
}

#[test]
fn a_draining_turn_is_saved_only_once() {
    check_held_turn(AgentState::Draining { requested_at: 1, acked: false }, AgentState::Draining { requested_at: 1, acked: true });
}

#[test]
fn restore_during_a_paused_save_cannot_count_the_same_turn_twice() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let record = resumed_antigravity(&eng, &dir);
    eng.hold_clock();
    let held = hold_look(&eng);
    let saved = eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: false }).unwrap();
    eng.stage2_hold.hold(key());
    let checking = Release(&eng.stage2_hold);
    append_answer(&record);
    drop(held);
    assert!(eng.stage2_hold.reached(60));
    eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
    eng.tree_restore(&CallerContext::operator(), target(), Default::default(), None, None).unwrap();
    eng.look_hold.hold(key());
    let after = Release(&eng.look_hold);
    drop(checking);
    assert!(eng.look_hold.reached(60));
    let steps = || eng.db.get_agent("site", BUILDER).unwrap().lineage.step_count;
    assert_eq!(steps(), saved.lineage.step_count + 1);
    let _done = next_look(&eng, after);
    assert_eq!(steps(), saved.lineage.step_count + 1);
    assert_eq!(state_of(&eng), AgentState::Idle);
}

#[test]
fn a_paused_prompt_acknowledges_without_a_new_turn() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    claude_at_rest(&eng, &dir);
    let held = hold_look(&eng);
    eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: false }).unwrap();
    let _done = next_look(&eng, held);
    assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
}

#[test]
fn a_paused_correction_is_saved_only_once() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (record, seq) = codex_screen_answer(&eng, &dir);
    let held = hold_look(&eng);
    let paused = AgentState::Paused { acked: true };
    let saved = eng.db.update_agent("site", BUILDER, |a| a.state = paused.clone()).unwrap();
    refuse_saves(&eng);
    tell(&record, &a_turn("t1", "Late answer.")[1..]);
    let held = next_look(&eng, held);
    assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message, saved.last_message);
    allow_saves(eng.db.path());
    let _done = next_look(&eng, next_look(&eng, held));
    let now = eng.db.get_agent("site", BUILDER).unwrap();
    assert_eq!(now.last_message.as_deref(), Some("Late answer."));
    assert_eq!(now.lineage.step_count, saved.lineage.step_count);
    assert_eq!(now.state, paused);
    let corrections = events_of(&eng, EventKind::AgentIdle).into_iter().filter(|e| e.payload["corrects"] == seq).count();
    assert_eq!(corrections, 1);
}

fn restore_with_a_draft(eng: &ArmadaEngine) {
    eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
    eng.tree_restore(&CallerContext::operator(), target(), Default::default(), None, None).unwrap();
    assert_eq!(state_of(eng), AgentState::Working);
}

fn restore_screen_answer(while_paused: bool) {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (record, seq) = codex_screen_answer(&eng, &dir);
    let mut held = hold_look(&eng);
    let saved = eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: true }).unwrap();
    let lead = eng.db.get_agent("site", "lead").unwrap();
    eng.db.set_wait_cursor(&lead.agent_id, &saved.agent_id, "site", seq, true).unwrap();
    let before = events_of(&eng, EventKind::AgentIdle).len();
    let finish = || tell(&record, &a_turn("t1", "Late answer.")[1..]);
    if while_paused {
        finish();
        held = next_look(&eng, held);
        assert_eq!(state_of(&eng), saved.state);
        assert_eq!(events_of(&eng, EventKind::AgentIdle)[before].payload["corrects"], seq);
    }
    restore_with_a_draft(&eng);
    if !while_paused {
        finish();
    }
    let _done = next_look(&eng, next_look(&eng, held));
    let now = eng.db.get_agent("site", BUILDER).unwrap();
    assert_eq!(now.state, AgentState::Idle);
    assert_eq!(now.last_message.as_deref(), Some("Late answer."));
    let ends = events_of(&eng, EventKind::AgentIdle);
    let new = ends[before..].iter().map(|e| (e.last_message.as_deref(), e.payload["corrects"].as_u64())).collect::<Vec<_>>();
    assert_eq!((now.lineage.step_count, new), (saved.lineage.step_count, vec![(Some("Late answer."), Some(seq))]));
    let request = Request::Wait { tree_id: "site".into(), handles: vec![BUILDER.into()], waits_for: vec![olo_armada_proto::WaitFor::Turn], timeout_secs: 1, peek: true };
    let Some(ResponseData::Waited(waited)) = ask(&eng, &agent_caller(&eng, "site", "lead"), request).data else { panic!("no wait reply") };
    let turns = waited.happenings.iter().map(|h| (h.words.as_deref(), h.corrects)).collect::<Vec<_>>();
    assert_eq!(turns, [(Some("Late answer."), Some(seq))]);
}

#[test]
fn a_correction_after_restore_only_updates_the_screen_answer() {
    restore_screen_answer(false);
}

#[test]
fn a_correction_before_restore_only_updates_the_screen_answer() {
    restore_screen_answer(true);
}

#[test]
fn a_correction_retries_from_working_without_counting_a_turn() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (record, seq) = codex_screen_answer(&eng, &dir);
    let held = hold_look(&eng);
    // Isolate the reader's decision from the watcher's Restore check.
    let saved = eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
    let before = events_of(&eng, EventKind::AgentIdle).len();
    refuse_saves(&eng);
    tell(&record, &a_turn("t1", "Late answer.")[1..]);
    let held = next_look(&eng, held);
    assert_eq!(state_of(&eng), AgentState::Working);
    assert_eq!(events_of(&eng, EventKind::AgentIdle).len(), before);
    allow_saves(eng.db.path());
    let _done = next_look(&eng, next_look(&eng, held));
    let now = eng.db.get_agent("site", BUILDER).unwrap();
    assert_eq!(now.state, AgentState::Idle);
    assert_eq!(now.last_message.as_deref(), Some("Late answer."));
    let ends = events_of(&eng, EventKind::AgentIdle);
    assert_eq!(ends[before].payload["corrects"], seq);
    assert_eq!((now.lineage.step_count, ends.len()), (saved.lineage.step_count, before + 1));
}

#[test]
fn restoring_an_idle_prompt_counts_only_the_next_turn() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let record = resumed_antigravity(&eng, &dir);
    eng.hold_clock();
    let held = hold_look(&eng);
    let counts = || (eng.db.get_agent("site", BUILDER).unwrap().lineage.step_count, events_of(&eng, EventKind::AgentIdle).len());
    let (steps, events) = counts();
    eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
    eng.tree_drain(&CallerContext::operator(), target(), true, 60, None).unwrap();
    restore_with_a_draft(&eng);
    let held = next_look(&eng, held);
    assert_eq!(state_of(&eng), AgentState::Idle);
    assert_eq!(counts(), (steps, events));
    assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    append_answer(&record);
    let _done = next_look(&eng, next_look(&eng, held));
    assert_eq!(counts(), (steps + 1, events + 1));
    assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
}

#[test]
fn a_message_delivered_after_restore_can_finish_before_the_next_look() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let record = resumed_antigravity(&eng, &dir);
    eng.hold_clock();
    let held = hold_look(&eng);
    let paused = eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: true }).unwrap();
    append_answer(&record);
    let held = next_look(&eng, held);
    let saved = eng.db.get_agent("site", BUILDER).unwrap();
    assert_eq!(saved.lineage.step_count, paused.lineage.step_count + 1);
    let before = events_of(&eng, EventKind::AgentIdle).len();
    restore_with_a_draft(&eng);
    deliver_before_look(&eng, held);
    let now = eng.db.get_agent("site", BUILDER).unwrap();
    assert_eq!(now.state, AgentState::Idle);
    assert_eq!(now.lineage.step_count, saved.lineage.step_count + 1);
    assert_eq!(events_of(&eng, EventKind::AgentIdle).len(), before + 1);
}

fn deliver_before_look(eng: &Arc<ArmadaEngine>, held: Release<'_>) {
    // The next message reaches the terminal before the watcher sees
    // Restore. Only the screen records this turn.
    eng.turn_clock(2100);
    let agent = eng.db.get_agent("site", BUILDER).unwrap();
    let sent = eng.deliver_begin(&agent, "Review the change.", &sam(), false, &Default::default(), &|_| Vec::new()).unwrap();
    assert!(matches!(sent, Delivering::Typed { .. }));
    let work = Path::new(&agent.manifest.cwd);
    until("message typed", 60, &|| std::fs::read_to_string(work.join("keys")).unwrap_or_default().contains("Review the change."));
    show(work, 1, &format!("Finished.\n{AGY_AT_REST}"));
    until("answer drawn", 60, &|| visible(eng, "Finished.") && visible(eng, "shortcuts"));
    eng.turn_clock(deliver::TAKEN_WITHIN.as_millis() as i64);
    let held = next_look(eng, held);
    assert!(eng.with_run(&key(), |m| m.typed.is_none()));
    assert_eq!(eng.deliver_finish(vec![sent])[0].status, DeliveryStatus::Delivered);
    finish_screen_turn(eng, held);
}

fn finish_screen_turn(eng: &ArmadaEngine, held: Release<'_>) {
    let held = next_look(eng, held);
    eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
    let _done = next_look(eng, held);
}

fn after_scrape<'a>(eng: &'a ArmadaEngine, held: Release<'_>) -> Release<'a> {
    eng.post_scrape_hold.hold(key());
    let scraped = Release(&eng.post_scrape_hold);
    drop(held);
    assert!(eng.post_scrape_hold.reached(60));
    scraped
}

fn turn_counts(eng: &Arc<ArmadaEngine>) -> (u64, usize) {
    (eng.db.get_agent("site", BUILDER).unwrap().lineage.step_count, events_of(eng, EventKind::AgentIdle).len())
}

fn pause_at_prompt(eng: &ArmadaEngine) {
    eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: true }).unwrap();
}

fn resume_receipt(eng: &ArmadaEngine) -> Option<olo_armada_proto::DeliveryRoad> {
    let messages = eng.db.list_inbox("site", BUILDER, false).unwrap();
    let resume = messages.iter().find(|m| m.body == "Resume work.").unwrap();
    eng.given_by(&resume.id)
}

#[test]
fn a_question_answer_cannot_revive_a_settled_restore() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = claude_at_rest(&eng, &dir);
    let held = hold_look(&eng);
    pause_at_prompt(&eng);
    restore_with_a_draft(&eng);
    let held = next_look(&eng, held);
    assert_eq!(state_of(&eng), AgentState::Idle);
    eng.db.take_kept_of("site", BUILDER, olo_armada_proto::DeliveryRoad::Typed, |_| true, |_| true).unwrap();
    let (steps, events) = turn_counts(&eng);
    eng.db
        .update_agent("site", BUILDER, |a| {
            a.state = AgentState::WaitingQuestion(olo_armada_proto::QuestionBox {
                question_id: "fruit".into(),
                prompt: "Which fruit?".into(),
                options: vec![],
                queued: false,
                raised_at: now_ms(),
                dialog: None,
            });
        })
        .unwrap();
    let scraped = after_scrape(&eng, held);
    let reply = operator(&eng, Request::AnswerQuestion { tree_id: "site".into(), handle: BUILDER.into(), question_id: "fruit".into(), answer: "pear".into() });
    assert!(reply.ok, "{reply:?}");
    until("answer typed", 60, &|| std::fs::read_to_string(work.join("keys")).unwrap_or_default().contains("pear"));
    eng.look_hold.hold(key());
    let next = Release(&eng.look_hold);
    drop(scraped);
    assert!(eng.look_hold.reached(60));
    assert_eq!(state_of(&eng), AgentState::Working);
    finish_screen_turn(&eng, next);
    assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
}

fn pi_prompt(eng: &Arc<ArmadaEngine>, dir: &Path) -> (PathBuf, PathBuf) {
    let (work, path) = pi_with_a_record(eng, dir);
    show(&work, 0, "\x1b[999;1H> ");
    assert!(start(eng, BUILDER).ok);
    until("Pi prompt", 60, &|| state_of(eng) == AgentState::Idle);
    eng.hold_clock();
    (work, path)
}

fn pi_answer(eng: &ArmadaEngine, work: &Path, path: &Path) {
    let mut record = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    std::io::Write::write_all(&mut record, b"{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"Finished.\"}}\n").unwrap();
    show(work, 1, "\x1b[999;1HFinished.\r\n> ");
    until("new Pi prompt", 60, &|| visible(eng, "Finished.") && visible(eng, ">"));
}

#[test]
fn a_pi_restore_can_finish_before_the_next_look() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, path) = pi_prompt(&eng, &dir);
    let held = hold_look(&eng);
    let (steps, events) = turn_counts(&eng);
    pause_at_prompt(&eng);
    eng.tree_restore(&CallerContext::operator(), target(), Default::default(), None, None).unwrap();
    assert_eq!(resume_receipt(&eng), Some(olo_armada_proto::DeliveryRoad::Typed));
    until("Pi received resume", 60, &|| std::fs::read_to_string(work.join("keys")).unwrap_or_default().contains("Resume work."));
    pi_answer(&eng, &work, &path);
    finish_screen_turn(&eng, held);
    assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
    assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    assert_eq!(state_of(&eng), AgentState::Idle);
}

#[test]
fn pi_exit_keeps_the_finished_answer_when_a_draft_is_on_screen() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, path) = pi_with_a_record(&eng, &dir);
    show(&work, 0, "\x1b[999;1HWorking…");
    assert!(start(&eng, BUILDER).ok);
    until("Pi at work", 60, &|| state_of(&eng) == AgentState::Working);
    let held = hold_look(&eng);
    pi_answer(&eng, &work, &path);
    let held = next_look(&eng, held);
    assert_eq!(words_told(&eng), ["Finished."]);
    show(&work, 2, "────────────────────────────────────────\r\nprivate draft\r\n────────────────────────────────────────\r\n~/site");
    until("Pi editor", 60, &|| visible(&eng, "private draft"));
    ends_by_itself(&eng);
    drop(held);
    until("Pi exit announced", 60, &|| !events_of(&eng, EventKind::AgentExited).is_empty());
    assert_eq!(events_of(&eng, EventKind::AgentExited)[0].last_message.as_deref(), Some("Finished."));
    assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Finished."));
}

fn person_input(eng: &ArmadaEngine, seq: u64, bytes: &[u8], keys: Vec<olo_armada_proto::PtyKey>) {
    let reply = operator(
        eng,
        Request::PtyInput {
            tree_id: "site".into(),
            handle: BUILDER.into(),
            bytes: bytes.to_vec(),
            writer: Some("zoe".into()),
            seq,
            typed: true,
            pty_id: Some(eng.ptys.get("site", BUILDER).unwrap().pty_id.clone()),
            keys,
        },
    );
    assert!(reply.ok, "{reply:?}");
}

// Keep the clock inside the typing guard. The resume message must
// still be queued when the watcher sees Pi back at the prompt.
fn pi_draft(before_pause: &[u8], after_restore: impl FnOnce(&ArmadaEngine), received: &[u8]) {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, _) = pi_prompt(&eng, &dir);
    let held = hold_look(&eng);
    let (steps, events) = turn_counts(&eng);
    if !before_pause.is_empty() {
        person_input(&eng, 1, before_pause, vec![]);
    }
    pause_at_prompt(&eng);
    restore_with_a_draft(&eng);
    assert_eq!(resume_receipt(&eng), None);
    after_restore(&eng);
    until("Pi received the keys", 60, &|| std::fs::read(work.join("keys")).unwrap_or_default() == received);
    let held = next_look(&eng, held);
    assert!(eng.person_typing(eng.with_run(&key(), |m| m.person_typed_at)));
    assert_eq!(resume_receipt(&eng), None);
    assert_eq!(turn_counts(&eng), (steps, events));
    assert_eq!(state_of(&eng), AgentState::Idle);
    assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    let _next = next_look(&eng, held);
    assert_eq!(turn_counts(&eng), (steps, events));
}

#[test]
fn pi_draft_typing_without_return_keeps_the_old_prompt() {
    pi_draft(b"", |eng| person_input(eng, 1, b"x", vec![]), b"x");
}

#[test]
fn pi_draft_empty_return_keeps_the_old_prompt() {
    pi_draft(b"", |eng| person_input(eng, 1, b"\r", vec![]), b"\r");
}

#[test]
fn pi_draft_deleted_before_return_keeps_the_old_prompt() {
    pi_draft(b"x", |eng| person_input(eng, 2, b"\x7f\r", vec![]), b"x\x7f\r");
}

#[test]
fn pi_draft_pasted_newline_and_modified_return_do_not_submit() {
    pi_draft(
        b"",
        |eng| {
            person_input(eng, 1, b"\x1b[200~One\nTwo\x1b[201~", vec![]);
            let mut key = codex_wait::key("enter", "");
            key.shift = true;
            person_input(eng, 2, b"\r", vec![key]);
        },
        b"\x1b[200~One\nTwo\x1b[201~\r",
    );
}

#[test]
fn pi_draft_replayed_write_does_not_submit_again() {
    pi_draft(b"x", |eng| person_input(eng, 1, b"x\r", vec![]), b"x");
}

mod queued_restore {
    use super::*;

    fn press(eng: &ArmadaEngine, key: &str) {
        let reply = operator(eng, Request::SendKey { tree_id: "site".into(), handle: BUILDER.into(), key: key.into() });
        assert!(reply.ok, "{reply:?}");
    }

    #[test]
    fn pi_return_after_left_and_delete_keeps_the_old_prompt() {
        pi_draft(b"x", |eng| person_input(eng, 2, b"\x1b[D\x1b[3~\r", vec![]), b"x\x1b[D\x1b[3~\r");
    }

    #[test]
    fn pi_ctrl_j_inserts_a_newline_without_submitting() {
        let mut j = codex_wait::key("j", "");
        j.ctrl = true;
        pi_draft(b"x", |eng| person_input(eng, 2, b"\n\x7f\x15", vec![j]), b"x\n\x7f\x15");
    }

    #[test]
    fn pi_escape_before_a_paste_does_not_submit_it() {
        pi_draft(
            b"",
            |eng| {
                press(eng, "escape");
                person_input(eng, 1, b"\x1b[200~One\nTwo\x1b[201~", vec![]);
            },
            b"\x1b\x1b[200~One\nTwo\x1b[201~",
        );
    }

    fn append(path: &Path, entry: serde_json::Value) {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{entry}").unwrap();
    }

    #[test]
    fn a_pi_answer_between_two_idle_looks_is_delivered_once() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, path) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        person_input(&eng, 1, b"Review this.\r", vec![]);
        append(&path, serde_json::json!({"type":"message", "id":"a1", "message":{"role":"user", "content":"Review this."}}));
        append(
            &path,
            serde_json::json!({"type":"message", "id":"a2", "parentId":"a1", "message":{
                "role":"assistant", "stopReason":"stop", "content":[{"type":"text","text":"The complete answer."}]
            }}),
        );
        show(&work, 1, "\x1b[999;1HThe complete answer.\r\n> ");
        until("Pi back at its prompt", 60, &|| visible(&eng, "The complete answer.") && visible(&eng, ">"));
        refuse_saves(&eng);
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps, events));
        allow_saves(eng.db.path());
        let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["The complete answer."]);
    }

    #[test]
    fn pi_does_not_count_a_late_transcript_as_another_turn() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, path) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        person_input(&eng, 1, b"Review this.\r", vec![]);
        show(&work, 1, "\x1b[999;1HWorking…");
        until("Pi at work", 60, &|| visible(&eng, "Working"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        // The model change proves Pi resumed the session. Both messages
        // are still in its write buffer when it draws the answer.
        append(&path, serde_json::json!({"type":"model_change","modelId":"private-test"}));
        show(&work, 2, "\x1b[999;1HPreview.\r\n> ");
        until("Pi prompt after its reply", 60, &|| visible(&eng, "Preview.") && visible(&eng, ">"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert_eq!(turn_counts(&eng), (steps + 1, events));
        append(&path, serde_json::json!({"type":"message","message":{"role":"user","content":"Review this."}}));
        append(&path, serde_json::json!({"type":"message","message":{"role":"assistant","stopReason":"stop","content":"The whole reply."}}));
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["The whole reply."]);
    }

    #[test]
    fn pi_retries_a_refused_idle_event_without_recounting_the_saved_step() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (_, path) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let sql = refuse_second_event(&eng);
        append(&path, serde_json::json!({"type":"message","message":{"role":"user","content":"Review this."}}));
        append(&path, serde_json::json!({"type":"message","message":{"role":"assistant","stopReason":"stop","content":"Second answer."}}));
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps + 1, events));
        sql.execute_batch("DROP TRIGGER refuse_second").unwrap();
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["Second answer."]);
    }

    #[test]
    fn pi_never_uses_an_answer_from_another_folder_at_the_sessions_path() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, path) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        show(&work, 1, "\x1b[999;1HWorking…");
        until("Pi at work", 60, &|| visible(&eng, "Working"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        let foreign = dir.join("elsewhere.jsonl");
        let header = serde_json::json!({"type":"session","id":RECORDED,"cwd":dir.to_string_lossy()});
        std::fs::write(&foreign, format!("{header}\n")).unwrap();
        append(&foreign, serde_json::json!({"type":"message","message":{"role":"user","content":"A different project."}}));
        append(&foreign, serde_json::json!({"type":"message","message":{"role":"assistant","stopReason":"stop","content":"Private answer."}}));
        std::fs::rename(foreign, &path).unwrap();
        show(&work, 2, "\x1b[999;1HBack at the prompt.\r\n> ");
        until("our Pi at its prompt", 60, &|| visible(&eng, "Back at the prompt.") && visible(&eng, ">"));
        finish_screen_turn(&eng, held);
        assert_ne!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Private answer."));
        assert!(words_told(&eng).iter().all(|words| !words.contains("Private answer.")));
    }

    #[test]
    fn pi_keeps_a_tool_call_and_its_retry_open_until_the_final_answer() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (_, path) = pi_prompt(&eng, &dir);
        let mut held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let row = |message: serde_json::Value| append(&path, serde_json::json!({"type":"message","message":message}));
        row(serde_json::json!({"role":"user","content":"Review this."}));
        row(serde_json::json!({"role":"assistant","stopReason":"toolUse","content":[{"type":"text","text":"Checking."},{"type":"toolCall","name":"read"}]}));
        held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        row(serde_json::json!({"role":"toolResult","content":"Read."}));
        row(serde_json::json!({"role":"user","content":"Check this too."}));
        row(serde_json::json!({"role":"assistant","stopReason":"error","errorMessage":"Temporarily unavailable.","content":[]}));
        held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        assert_eq!(turn_counts(&eng), (steps, events));
        row(serde_json::json!({"role":"assistant","stopReason":"stop","content":"Both checked."}));
        held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["Both checked."]);
        row(serde_json::json!({"role":"user","content":"Finish silently."}));
        row(serde_json::json!({"role":"assistant","stopReason":"stop","content":[]}));
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 2, events + 2));
        assert!(events_of(&eng, EventKind::AgentIdle).last().unwrap().last_message.is_none());
        assert!(eng.db.get_agent("site", BUILDER).unwrap().last_message.is_none());
    }

    #[test]
    fn pi_finishes_a_tool_call_and_retries_a_refused_reply_across_handoff() {
        use std::os::unix::ffi::OsStrExt as _;
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, original) = pi_with_a_record(&eng, &dir);
        // Pi can keep a session under a working folder whose Unix
        // name cannot be written directly in the JSON handoff.
        let folder = original.parent().unwrap().join(std::ffi::OsStr::from_bytes(b"pi-\xff"));
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join(original.file_name().unwrap());
        std::fs::rename(original, &path).unwrap();
        show(&work, 0, "\x1b[999;1H> ");
        assert!(start(&eng, BUILDER).ok);
        until("Pi prompt", 60, &|| state_of(&eng) == AgentState::Idle);
        eng.hold_clock();
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let handoff = || {
            let pty = eng.ptys.get("site", BUILDER).unwrap();
            let entry = serde_json::from_value(serde_json::json!({
                "tree_id":"site","handle":BUILDER,"pty_id":pty.pty_id,
                "pid":pty.pid,"cols":80,"rows":24,"master_fd":-1
            }))
            .unwrap();
            let wire = serde_json::to_vec(&eng.open_turns()).unwrap();
            let (codex, agy, pi) = serde_json::from_slice(&wire).unwrap();
            // Make a new reader from the handed-over plan alone.
            eng.runs.lock().unwrap().remove(&key());
            eng.take_up_turns(&[entry], codex, agy, pi);
        };
        append(&path, serde_json::json!({"type":"message","message":{"role":"user","content":"Review this."}}));
        append(&path, serde_json::json!({"type":"message","message":{"role":"assistant","stopReason":"toolUse","content":"Reading."}}));
        let held = next_look(&eng, held);
        handoff();
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        append(&path, serde_json::json!({"type":"message","message":{"role":"assistant","stopReason":"stop","content":"First answer."}}));
        refuse_saves(&eng);
        let held = next_look(&eng, held);
        allow_saves(eng.db.path());
        assert_eq!(turn_counts(&eng), (steps, events));
        handoff();
        append(&path, serde_json::json!({"type":"message","message":{"role":"user","content":"Review this too."}}));
        append(&path, serde_json::json!({"type":"message","message":{"role":"assistant","stopReason":"stop","content":"Second answer."}}));
        let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
        assert_eq!(turn_counts(&eng), (steps + 2, events + 2));
        assert_eq!(words_told(&eng), ["First answer.", "Second answer."]);
    }

    #[test]
    fn pi_reads_the_first_turn_of_a_new_session_from_the_start() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, _) = pi_with_a_record(&eng, &dir);
        eng.db
            .update_agent("site", BUILDER, |a| {
                a.lineage.conversation_id = None;
                a.lineage.conversation_cli = None;
            })
            .unwrap();
        let (steps, events) = turn_counts(&eng);
        assert!(start(&eng, BUILDER).ok);
        // On a slow start the watcher sees a blank terminal before Pi
        // draws its first prompt. No one has asked a question yet.
        let held = next_look(&eng, hold_look(&eng));
        assert_eq!(state_of(&eng), AgentState::Starting);
        show(&work, 0, "\x1b[999;1H> ");
        until("fresh Pi prompt", 60, &|| visible(&eng, ">"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Idle);
        // The prompt announces Idle. Only an answer adds a step.
        assert_eq!(turn_counts(&eng), (steps, events + 1));
        assert!(words_told(&eng).is_empty());
        eng.hold_clock();
        let lineage = eng.db.get_agent("site", BUILDER).unwrap().lineage;
        assert!(lineage.fresh_unconfirmed);
        let id = lineage.conversation_id.unwrap();
        let file = dir.join("pi-records").join(format!("2026-12-23_{id}.jsonl"));
        let session = serde_json::json!({"type":"session","id":id,"cwd":work});
        std::fs::write(&file, format!("{session}\n")).unwrap();
        append(&file, serde_json::json!({"type":"message","message":{"role":"user","content":"First request."}}));
        append(&file, serde_json::json!({"type":"message","message":{"role":"assistant","stopReason":"stop","content":"First answer."}}));
        show(&work, 1, "\x1b[999;1HFirst answer.\r\n> ");
        until("Pi's first answer", 60, &|| {
            let screen = eng.ptys.get("site", BUILDER).unwrap().active_screen_text();
            screen.contains("First answer.") && screen.trim_end().ends_with('>')
        });
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 2));
        assert_eq!(words_told(&eng), ["First answer."]);
        assert!(!eng.db.get_agent("site", BUILDER).unwrap().lineage.fresh_unconfirmed);
    }

    #[test]
    fn pi_restore_with_a_local_command_does_not_claim_a_turn() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, _) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        let before = turn_counts(&eng);
        pause_at_prompt(&eng);
        eng.tree_restore(&CallerContext::operator(), target(), Default::default(), None, Some("/help".into())).unwrap();
        until("Pi received /help", 60, &|| std::fs::read_to_string(work.join("keys")).unwrap_or_default().contains("/help"));
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), before);
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    }

    #[test]
    fn pi_exit_does_not_tell_the_others_an_unsent_draft() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, _) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        show(&work, 1, "────────────────────────────────────────\r\nprivate draft\r\n────────────────────────────────────────\r\n~/site\r\n4%/100k");
        until("Pi draft editor", 60, &|| visible(&eng, "private draft") && visible(&eng, "4%/100k"));
        ends_by_itself(&eng);
        drop(held);
        until("Pi exit announced", 60, &|| !events_of(&eng, EventKind::AgentExited).is_empty());
        assert!(events_of(&eng, EventKind::AgentExited)[0].last_message.is_none());
        assert!(eng.db.get_agent("site", BUILDER).unwrap().last_message.is_none());
    }

    #[test]
    fn a_second_restore_before_the_first_look_keeps_the_reply_in_between() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        claude_prompt(&eng);
        append(&path, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
        append(&path, claude_answer("Between pauses."));
        show(&work, 1, &CLAUDE_IDLE.replace("Done.", "Between pauses."));
        until("the answer between pauses", 60, &|| visible(&eng, "Between pauses.") && visible(&eng, "shortcuts"));
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["Between pauses."]);
    }

    fn repeated_bare_restore(replies: &[&str]) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec!["--bare".into()]);
        claude_record(&eng, &work, RECORDED);
        current(&eng, RECORDED);
        show(&work, 0, CLAUDE_IDLE);
        assert!(start(&eng, BUILDER).ok);
        until("bare Claude at its prompt", 60, &|| state_of(&eng) == AgentState::Idle);
        eng.hold_clock();
        let mut held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        // Claude can update the session before it writes the user's
        // prompt. This proves it resumed the right conversation.
        append(&path, serde_json::json!({"type":"file-history-snapshot","messageId":"before-prompt","snapshot":{}}));
        for (i, _) in replies.iter().enumerate() {
            person_input(&eng, i as u64 + 1, format!("Request {i}.\r").as_bytes(), vec![]);
            show(&work, 2 * i + 1, THINKING);
            until("Claude working", 60, &|| visible(&eng, "Thinking"));
            held = next_look(&eng, held);
            let preview = format!("Preview {i}.");
            show(&work, 2 * i + 2, &CLAUDE_IDLE.replace("Done.", &preview));
            until("Claude answered on screen", 60, &|| visible(&eng, &preview) && visible(&eng, "shortcuts"));
            held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Idle);
            assert_eq!(turn_counts(&eng), (steps + i as u64 + 1, events));
            pause_at_prompt(&eng);
            restore_with_a_draft(&eng);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + i as u64 + 1, events));
        }
        if replies.len() == 1 {
            pause_at_prompt(&eng);
            restore_with_a_draft(&eng);
        }
        for (i, answer) in replies.iter().enumerate() {
            append(&path, serde_json::json!({"type":"user","message":{"role":"user","content":format!("Request {i}.")}}));
            append(&path, claude_answer(answer));
        }
        for _ in 0..4 {
            held = next_look(&eng, held);
        }
        assert_eq!(turn_counts(&eng), (steps + replies.len() as u64, events + replies.len()));
        assert_eq!(words_told(&eng), replies);
    }

    #[test]
    fn bare_claude_counts_one_late_prompt_once_across_two_restores() {
        repeated_bare_restore(&["First answer."]);
    }

    #[test]
    fn bare_claude_counts_two_late_prompts_once_each_across_two_restores() {
        repeated_bare_restore(&["First answer.", "Second answer."]);
    }

    fn unfinished_row(path: &Path, entry: serde_json::Value) -> std::fs::File {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        write!(file, "{entry}").unwrap();
        file
    }

    fn without_hooks(flags: Vec<String>, resumed: bool, answered: bool) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), flags);
        if resumed {
            claude_record(&eng, &work, RECORDED);
            current(&eng, RECORDED);
        }
        show(&work, 0, CLAUDE_IDLE);
        assert!(start(&eng, BUILDER).ok);
        until("Claude prompt without hooks", 60, &|| state_of(&eng) == AgentState::Idle);
        eng.hold_clock();
        let held = hold_look(&eng);
        assert!(!eng.with_run(&key(), |m| m.hooked));
        let id = eng.db.get_agent("site", BUILDER).unwrap().lineage.conversation_id.unwrap();
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), &id);
        assert_eq!(record.exists(), resumed);
        let (steps, events) = turn_counts(&eng);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        person_input(&eng, 1, b"Review this.\r", vec![]);
        until("Claude received the keys", 60, &|| std::fs::read(work.join("keys")).unwrap_or_default() == b"Review this.\r");
        if answered {
            if !resumed {
                claude_record(&eng, &work, &id);
            }
            append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":"Finished."}}));
            show(&work, 1, &CLAUDE_IDLE.replace("Done.", "Finished."));
            until("new Claude prompt", 60, &|| visible(&eng, "Finished.") && visible(&eng, "shortcuts"));
        }
        let _held = next_look(&eng, next_look(&eng, held));
        assert_eq!(resume_receipt(&eng), None);
        assert_eq!(turn_counts(&eng), (steps + u64::from(answered), events + usize::from(answered)));
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert_eq!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()), resumed && !answered);
        if answered {
            let saved = eng.db.get_agent("site", BUILDER).unwrap();
            assert_eq!(saved.lineage.transcript_path.as_deref(), record.to_str());
            assert!(!saved.lineage.fresh_unconfirmed);
            assert!(!resumed || saved.lineage.resume_verified);
            assert_eq!(words_told(&eng), ["Finished."]);
        }
    }

    #[test]
    fn bare_claude_counts_a_persons_reply_and_verifies_resume() {
        without_hooks(vec!["--bare".into()], true, true);
    }

    #[test]
    fn bare_claude_keeps_verification_pending_with_an_unchanged_record() {
        without_hooks(vec!["--bare".into()], true, false);
    }

    #[test]
    fn claude_with_a_settings_file_finds_its_first_record() {
        without_hooks(vec!["--settings".into(), "settings.json".into()], false, true);
    }

    #[test]
    fn claude_with_disabled_hooks_counts_a_resumed_turn() {
        without_hooks(vec![r#"--settings={"disableAllHooks":true}"#.into()], true, true);
    }

    #[test]
    fn a_prompt_hook_can_arrive_before_the_final_words() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        hooked(&eng, &agent_caller(&eng, "site", BUILDER), CliKind::Claude, serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":"Review this."}));
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps, events));
        assert_eq!(state_of(&eng), AgentState::Working);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":"Finished."}}));
        let _held = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["Finished."]);
    }

    #[test]
    fn a_pause_during_the_save_at_a_settled_prompt_defers_the_whole_turn() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        claude_prompt(&eng);
        append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
        append(&record, claude_answer("Finished."));
        eng.record_hold.hold(key());
        let reading = Release(&eng.record_hold);
        drop(held);
        assert!(eng.record_hold.reached(60));
        pause_at_prompt(&eng);
        eng.look_hold.hold(key());
        let held = Release(&eng.look_hold);
        drop(reading);
        assert!(eng.look_hold.reached(60));
        assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
        let paused = turn_counts(&eng);
        restore_with_a_draft(&eng);
        let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
        assert_eq!((paused, turn_counts(&eng)), ((steps, events), (steps + 1, events + 1)));
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert_eq!(words_told(&eng), ["Finished."]);
        assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Finished."));
        assert_eq!(resume_receipt(&eng), None);
    }

    #[test]
    fn restore_watch_expires_a_cancelled_submission_at_a_settled_prompt() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let before = turn_counts(&eng);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        show(&work, 1, &CLAUDE_IDLE.replace("❯ ", "❯ unfinished draft"));
        until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
        claude_prompt(&eng);
        let held = next_look(&eng, held);
        eng.turn_clock(59_999);
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        eng.turn_clock(1);
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert_eq!(turn_counts(&eng), before);
        assert_eq!(resume_receipt(&eng), None);
        assert!(eng.with_run(&key(), |m| m.prompt.restore == Restore::None));
    }

    #[test]
    fn an_answer_already_due_at_restore_belongs_to_the_previous_turn() {
        for announced in [false, true] {
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            let (steps, events) = turn_counts(&eng);
            eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
            let mut held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events));
            if announced {
                eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            }
            pause_at_prompt(&eng);
            restore_with_a_draft(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":"Finished."}}));
            let _done = next_look(&eng, next_look(&eng, held));
            assert_eq!(resume_receipt(&eng), None);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1 + usize::from(announced)));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Finished."));
            if announced {
                let idle = events_of(&eng, EventKind::AgentIdle);
                assert_eq!(idle[events + 1].payload["corrects"], idle[events].seq);
            }
        }
    }

    fn delayed_claude_record(hooked_run: bool, resumed: bool) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let flags = if hooked_run { vec![] } else { vec!["--bare".into()] };
        let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), flags);
        if resumed {
            claude_record(&eng, &work, RECORDED);
            current(&eng, RECORDED);
        }
        show(&work, 0, CLAUDE_IDLE);
        assert!(start(&eng, BUILDER).ok);
        until("Claude prompt", 60, &|| state_of(&eng) == AgentState::Idle);
        eng.hold_clock();
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let id = eng.db.get_agent("site", BUILDER).unwrap().lineage.conversation_id.unwrap();
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), &id);
        if resumed {
            append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":"Earlier."}}));
        }
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        if hooked_run {
            hooked(&eng, &agent_caller(&eng, "site", BUILDER), CliKind::Claude, serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":"Review this."}));
        } else {
            person_input(&eng, 1, b"Review this.\r", vec![]);
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
        }
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng).1, events);
        if !resumed {
            claude_record(&eng, &work, &id);
        }
        append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":"Finished."}}));
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(resume_receipt(&eng), None);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["Finished."]);
        assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().lineage.transcript_path.as_deref(), record.to_str());
    }

    #[test]
    fn bare_claude_can_record_the_prompt_before_the_answer() {
        delayed_claude_record(false, true);
    }

    #[test]
    fn the_prompt_hook_never_repeats_a_previous_answer() {
        delayed_claude_record(true, true);
    }

    #[test]
    fn the_prompt_hook_can_precede_the_first_transcript() {
        delayed_claude_record(true, false);
    }

    fn claude_prompt(eng: &Arc<ArmadaEngine>) {
        hooked(eng, &agent_caller(eng, "site", BUILDER), CliKind::Claude, serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":"Review this."}));
    }

    fn claude_answer(words: &str) -> serde_json::Value {
        serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":words}})
    }

    #[test]
    fn a_short_claude_turn_between_idle_readings_keeps_its_reply_once() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        let mut held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let agent = agent_caller(&eng, "site", BUILDER);
        // A late row for the old prompt cannot answer the new request.
        append(&record, claude_answer("Old reply."));
        for n in 1..=2 {
            // The program finishes before the watcher sees a busy screen.
            let prompt = format!("Review {n}.");
            hooked(&eng, &agent, CliKind::Claude, serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":RECORDED,"prompt":prompt}));
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":prompt}}));
            append(&record, claude_answer("Ready."));
            hooked(&eng, &agent, CliKind::Claude, serde_json::json!({"hook_event_name":"Stop","session_id":RECORDED,"last_assistant_message":"Ready."}));
            let shown = format!("❯ Review {n}.");
            show(&work, n, &format!("{shown}\r\n{}", CLAUDE_IDLE.replace("Done.", "Ready.")));
            until("Claude returned to its prompt", 60, &|| visible(&eng, &shown));
            held = next_look(&eng, next_look(&eng, held));
            assert_eq!(turn_counts(&eng), (steps + n as u64, events + n));
            assert_eq!(words_told(&eng), vec!["Ready."; n]);
        }
    }

    #[test]
    fn two_short_claude_turns_before_one_read_keep_both_answers() {
        adjacent_claude_turns(false, false);
    }

    #[test]
    fn two_claude_answers_between_work_and_idle_reach_their_waiters() {
        adjacent_claude_turns(true, false);
    }

    #[test]
    fn a_canceled_claude_prompt_cannot_take_the_next_answer() {
        for working in [false, true] {
            adjacent_claude_turns(working, true);
        }
    }

    fn adjacent_claude_turns(working: bool, canceled: bool) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        let mut held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let agent = agent_caller(&eng, "site", BUILDER);
        for (prompt, reply) in [("First?", "First."), ("Second?", "Second.")] {
            hooked(&eng, &agent, CliKind::Claude, serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":RECORDED,"prompt":prompt}));
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":prompt}}));
            if working && prompt == "First?" {
                show(&work, 1, THINKING);
                until("work visible", 60, &|| visible(&eng, "Thinking"));
                held = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Working);
            }
            // Escape restores the draft. Claude leaves the first user row
            // in the file and reports Stop only for the resubmission.
            if canceled && prompt == "First?" {
                continue;
            }
            append(&record, claude_answer(reply));
            hooked(&eng, &agent, CliKind::Claude, serde_json::json!({"hook_event_name":"Stop","session_id":RECORDED,"last_assistant_message":reply}));
        }
        show(&work, if working { 2 } else { 1 }, &CLAUDE_IDLE.replace("Done.", "Second."));
        until("second response visible", 60, &|| visible(&eng, "Second."));
        let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
        let expected: &[&str] = if canceled { &["Second."] } else { &["First.", "Second."] };
        assert_eq!(words_told(&eng), expected);
        assert_eq!(turn_counts(&eng), (steps + expected.len() as u64, events + expected.len()));
    }

    fn prompt_then_work(cli: CliKind) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let pi = cli == CliKind::Pi;
        let (work, record) = if pi {
            pi_prompt(&eng, &dir)
        } else {
            let work = claude_at_rest(&eng, &dir);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            (work, record)
        };
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        if pi {
            person_input(&eng, 1, b"Review this.\r", vec![]);
        } else {
            claude_prompt(&eng);
        }
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng).1, events);
        show(&work, 1, if pi { "\x1b[999;1HWorking…" } else { THINKING });
        until("work visible", 60, &|| visible(&eng, if pi { "Working" } else { "Thinking" }));
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps, events));
        assert_eq!(state_of(&eng), AgentState::Working);
        if pi {
            assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
            append(&record, serde_json::json!({"type":"message","message":{"role":"assistant","content":"Finished."}}));
            show(&work, 2, "\x1b[999;1HFinished.\r\n> ");
        } else {
            append(&record, claude_answer("Finished."));
            show(&work, 2, &CLAUDE_IDLE.replace("Done.", "Finished."));
        }
        until("answer visible", 60, &|| visible(&eng, "Finished.") && visible(&eng, if pi { ">" } else { "shortcuts" }));
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(resume_receipt(&eng), None);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["Finished."]);
        assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    }

    #[test]
    fn a_claude_hook_does_not_finish_the_turn_that_just_started() {
        prompt_then_work(CliKind::Claude);
    }

    #[test]
    fn a_pi_prompt_does_not_finish_the_turn_that_just_started() {
        prompt_then_work(CliKind::Pi);
    }

    mod claude_reply {
        use super::*;

        fn pause_during_work<'a>(eng: &'a Arc<ArmadaEngine>, work: &Path, held: Release<'_>) -> Release<'a> {
            show(work, 1, THINKING);
            until("work visible", 60, &|| visible(eng, "Thinking"));
            let held = next_look(eng, held);
            assert_eq!(state_of(eng), AgentState::Working);
            eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: false }).unwrap();
            held
        }

        enum Preview {
            Running,
            Acknowledged,
            FollowedByPrompt,
        }

        fn preview(screen: &str, timing: Preview) {
            let during_pause = !matches!(timing, Preview::Running);
            let following = matches!(timing, Preview::FollowedByPrompt);
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            let (steps, events) = turn_counts(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            if !matches!(timing, Preview::Acknowledged) {
                append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":"Checking."}}));
            }
            let mut held = pause_during_work(&eng, &work, held);
            if !during_pause {
                restore_with_a_draft(&eng);
                held = next_look(&eng, held);
            }
            show(&work, 2, screen);
            until("draft visible", 60, &|| visible(&eng, "private") && visible(&eng, "shortcuts"));
            held = next_look(&eng, held);
            if during_pause {
                assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
                restore_with_a_draft(&eng);
                if following {
                    claude_prompt(&eng);
                }
                held = next_look(&eng, held);
            }
            let saved = eng.db.get_agent("site", BUILDER).unwrap().last_message;
            assert_eq!(turn_counts(&eng), (steps + 1, events));
            if following {
                append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
            }
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
            let held = next_look(&eng, held);
            let idle = events_of(&eng, EventKind::AgentIdle);
            assert_eq!(idle.len(), events + 1);
            for text in [saved.as_deref(), idle[events].last_message.as_deref()] {
                assert!(matches!(text, None | Some("Checking." | "● Done.")), "{text:?}");
            }
            if !following {
                append(&record, claude_answer("Full answer."));
                let _done = next_look(&eng, held);
                let corrected = events_of(&eng, EventKind::AgentIdle);
                assert_eq!(corrected[events + 1].payload["corrects"], idle[events].seq);
                assert_eq!(corrected[events + 1].last_message.as_deref(), Some("Full answer."));
                assert_eq!(turn_counts(&eng).0, steps + 1);
            }
        }

        #[test]
        fn a_wrapped_draft_stays_out_of_the_saved_preview_and_idle_event() {
            preview(&CLAUDE_IDLE.replace("❯ ", "❯ unfinished draft\r\n  private continuation"), Preview::Running);
        }

        #[test]
        fn a_nonbreaking_space_keeps_the_draft_inside_the_editor() {
            preview(&CLAUDE_IDLE.replace("❯ ", "❯\u{a0}private draft"), Preview::Running);
        }

        #[test]
        fn a_paused_preview_excludes_the_boxed_editor_and_footer() {
            preview(
                "● Done.\r\n╭────────────────────────╮\r\n│ > private draft        │\r\n│   another line         │\r\n╰────────────────────────╯\r\n  ? for shortcuts\r\n",
                Preview::FollowedByPrompt,
            );
        }

        #[test]
        fn a_paused_preview_awaits_its_own_record_with_the_draft_still_visible() {
            preview(&CLAUDE_IDLE.replace("❯ ", "❯\r\n  private continuation"), Preview::Acknowledged);
        }

        fn crossing_answer(only_newline: bool) {
            use std::io::Write as _;
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            let (steps, events) = turn_counts(&eng);
            let held = pause_during_work(&eng, &work, held);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            let answer = claude_answer("First answer.").to_string();
            let split = if only_newline { answer.len() } else { answer.len() / 2 };
            let mut file = std::fs::OpenOptions::new().append(true).open(&record).unwrap();
            file.write_all(&answer.as_bytes()[..split]).unwrap();
            restore_with_a_draft(&eng);
            let held = next_look(&eng, held);
            writeln!(file, "{}", &answer[split..]).unwrap();
            show(&work, 2, &CLAUDE_IDLE.replace("Done.", "answer."));
            until("tail visible", 60, &|| visible(&eng, "answer.") && visible(&eng, "shortcuts"));
            let _done = next_look(&eng, next_look(&eng, held));
            assert_eq!(words_told(&eng), ["First answer."]);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("First answer."));
        }

        #[test]
        fn a_running_turn_keeps_its_answer_split_by_restore() {
            crossing_answer(false);
        }

        #[test]
        fn a_running_turn_keeps_its_answer_when_only_the_newline_is_late() {
            crossing_answer(true);
        }

        enum PartialTurn {
            Answer,
            BeforeBytes,
            NextScreen,
            Prompt,
            AfterPreview,
            Interrupted,
        }

        fn partial_turn(acknowledged: bool, timing: PartialTurn) {
            use std::io::Write as _;
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            let (steps, events) = turn_counts(&eng);
            let mut held = pause_during_work(&eng, &work, held);
            let screen = CLAUDE_IDLE.replace("Done.", "Preview.").replace("❯ ", "❯ unfinished draft\r\n  private continuation");
            if acknowledged {
                show(&work, 2, &screen);
                until("draft visible", 60, &|| visible(&eng, "private") && visible(&eng, "shortcuts"));
                held = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
            }
            assert_eq!(turn_counts(&eng), (steps, events));
            restore_with_a_draft(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            let input = || serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}});
            let prompt = matches!(timing, PartialTurn::Prompt);
            let next_screen = matches!(timing, PartialTurn::NextScreen);
            let file = if prompt {
                append(&record, claude_answer("First answer."));
                Some(unfinished_row(&record, input()))
            } else if matches!(timing, PartialTurn::BeforeBytes) {
                None
            } else {
                Some(unfinished_row(&record, claude_answer("First answer.")))
            };
            if !acknowledged {
                // This is still the original turn's busy screen.
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps, events));
                if next_screen {
                    claude_prompt(&eng);
                    show(&work, 2, &screen.replace("Preview.", "Second on screen."));
                } else {
                    show(&work, 2, &screen);
                }
                until("draft visible", 60, &|| visible(&eng, "private") && visible(&eng, "shortcuts"));
            }
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + usize::from(prompt)));
            let saved = eng.db.get_agent("site", BUILDER).unwrap().last_message;
            assert_eq!(saved.as_deref(), (!next_screen).then_some(if prompt { "First answer." } else { "● Preview." }));
            let preview = next_screen || matches!(timing, PartialTurn::AfterPreview | PartialTurn::Interrupted);
            if preview {
                eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64 - 1);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events));
                eng.turn_clock(1);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
                assert_eq!(events_of(&eng, EventKind::AgentIdle)[events].last_message, saved);
            }
            if matches!(timing, PartialTurn::Interrupted) {
                drop(file);
                eng.turn_clock(59_999);
                held = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Working);
                eng.turn_clock(1);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
                assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message, saved);
            } else {
                if let Some(mut file) = file {
                    writeln!(file).unwrap();
                } else {
                    append(&record, claude_answer("First answer."));
                }
                if !next_screen {
                    claude_prompt(&eng);
                }
                if !prompt {
                    append(&record, input());
                }
                append(&record, claude_answer("Second answer."));
                held = next_look(&eng, next_look(&eng, next_look(&eng, held)));
                let first = events + usize::from(preview);
                assert_eq!(turn_counts(&eng), (steps + 2, first + 2));
                let idle = events_of(&eng, EventKind::AgentIdle);
                assert_eq!(idle[first].last_message.as_deref(), Some("First answer."));
                assert_eq!(idle[first].payload["corrects"].as_u64(), preview.then_some(idle[events].seq));
                assert_eq!(idle[first + 1].last_message.as_deref(), Some("Second answer."));
                assert!(idle[first + 1].payload.get("corrects").is_none());
                assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Second answer."));
            }
            assert_eq!(state_of(&eng), AgentState::Idle);
            assert!(eng.with_run(&key(), |m| m.prompt.restore == Restore::None));
            assert_eq!(resume_receipt(&eng), None);
            drop(held);
        }

        #[test]
        fn idle_handoff_before_the_first_byte_of_a_paused_reply() {
            partial_turn(true, PartialTurn::BeforeBytes);
        }

        #[test]
        fn idle_handoff_never_previews_the_next_screen_for_the_first_request() {
            partial_turn(false, PartialTurn::NextScreen);
        }

        #[test]
        fn idle_handoff_starts_the_second_wait_when_the_paused_answer_is_announced() {
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            let (steps, events) = turn_counts(&eng);
            let held = pause_during_work(&eng, &work, held);
            show(&work, 2, &CLAUDE_IDLE.replace("❯ ", "❯ unfinished draft"));
            until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
            let held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
            restore_with_a_draft(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            append(&record, claude_answer("First answer."));
            claude_prompt(&eng);
            let held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            assert_eq!(words_told(&eng), ["First answer."]);
            eng.turn_clock(59_999);
            let held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Working);
            eng.turn_clock(1);
            let _done = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Idle);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            assert!(eng.with_run(&key(), |m| m.prompt.restore == Restore::None));
            assert_eq!(resume_receipt(&eng), None);
        }

        #[test]
        fn a_partial_turn_at_pause_keeps_the_next_reply() {
            partial_turn(true, PartialTurn::Answer);
        }

        #[test]
        fn a_partial_turn_still_running_at_restore_keeps_the_next_reply() {
            partial_turn(false, PartialTurn::Answer);
        }

        #[test]
        fn a_partial_turn_with_only_the_next_prompt_unfinished_keeps_both_replies() {
            partial_turn(false, PartialTurn::Prompt);
        }

        #[test]
        fn a_partial_turn_at_pause_corrects_its_preview_before_the_next_reply() {
            partial_turn(true, PartialTurn::AfterPreview);
        }

        #[test]
        fn a_partial_turn_at_pause_waits_a_full_minute_after_its_preview() {
            partial_turn(true, PartialTurn::Interrupted);
        }

        #[test]
        fn a_partial_turn_still_running_at_restore_waits_a_full_minute_after_its_preview() {
            partial_turn(false, PartialTurn::Interrupted);
        }

        enum Pending {
            Prompt,
            FirstPrompt,
            EarlierReply,
            EarlierReplyAtTimeout,
            RestoredAgain,
            RestoredAfterTimeout,
            EmptyReply,
        }

        fn counted_screen(announced: bool, pending: Pending) {
            use std::io::Write as _;
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let fresh = matches!(pending, Pending::FirstPrompt);
            let work = if fresh {
                let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
                show(&work, 0, CLAUDE_IDLE);
                assert!(start(&eng, BUILDER).ok);
                until("Claude prompt", 60, &|| state_of(&eng) == AgentState::Idle);
                eng.hold_clock();
                work
            } else {
                claude_at_rest(&eng, &dir)
            };
            let held = hold_look(&eng);
            let (steps, events) = turn_counts(&eng);
            let id = eng.db.get_agent("site", BUILDER).unwrap().lineage.conversation_id.unwrap();
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), &id);
            let input = || serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}});
            claude_prompt(&eng);
            let first = fresh.then(|| {
                assert!(!record.exists());
                std::fs::create_dir_all(record.parent().unwrap()).unwrap();
                std::fs::File::create_new(&record).unwrap();
                unfinished_row(&record, input())
            });
            eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
            let mut held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events));
            let preview = eng.db.get_agent("site", BUILDER).unwrap().last_message;
            assert!(preview.is_some());
            if announced {
                eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            }
            pause_at_prompt(&eng);
            let again = matches!(pending, Pending::RestoredAgain | Pending::RestoredAfterTimeout);
            let earlier = again || matches!(pending, Pending::EarlierReply | Pending::EarlierReplyAtTimeout);
            let mut file = first.unwrap_or_else(|| unfinished_row(&record, if earlier { claude_answer("Earlier answer.") } else { input() }));
            restore_with_a_draft(&eng);
            writeln!(file).unwrap();
            let empty = matches!(pending, Pending::EmptyReply);
            if earlier || empty {
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events + usize::from(announced)));
                assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message, preview);
            }
            let timeout = matches!(pending, Pending::EarlierReplyAtTimeout | Pending::RestoredAfterTimeout);
            if timeout {
                eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
                eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
                assert_eq!(events_of(&eng, EventKind::AgentIdle)[events].last_message, preview);
            }
            if again {
                pause_at_prompt(&eng);
                restore_with_a_draft(&eng);
            }
            if earlier {
                append(&record, input());
            }
            let expected = (!empty).then_some("Finished.");
            append(&record, claude_answer(expected.unwrap_or_default()));
            let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
            assert_eq!(resume_receipt(&eng), None);
            let corrected = announced || timeout;
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1 + usize::from(corrected)));
            let idle = events_of(&eng, EventKind::AgentIdle);
            let answer = idle.last().unwrap();
            assert_eq!(answer.last_message.as_deref(), expected);
            assert_eq!(answer.payload["corrects"].as_u64(), corrected.then_some(idle[events].seq));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), expected);
            assert_eq!(state_of(&eng), AgentState::Idle);
        }

        #[test]
        fn a_crossing_prompt_keeps_the_held_answer_with_its_step() {
            counted_screen(false, Pending::Prompt);
        }

        #[test]
        fn a_crossing_prompt_keeps_the_correction_with_its_preview() {
            counted_screen(true, Pending::Prompt);
        }

        #[test]
        fn a_counted_turn_keeps_the_first_prompt_created_after_idle() {
            counted_screen(false, Pending::FirstPrompt);
        }

        #[test]
        fn a_counted_turn_corrects_the_first_preview_in_a_fresh_session() {
            counted_screen(true, Pending::FirstPrompt);
        }

        #[test]
        fn a_counted_turn_ignores_an_older_reply_during_an_idle_look() {
            counted_screen(false, Pending::EarlierReply);
        }

        #[test]
        fn a_counted_turn_never_corrects_a_preview_with_an_older_reply() {
            counted_screen(true, Pending::EarlierReply);
        }

        #[test]
        fn a_counted_turn_keeps_the_prompt_boundary_after_timeout() {
            counted_screen(false, Pending::EarlierReplyAtTimeout);
        }

        #[test]
        fn a_counted_turn_clears_the_held_preview_on_an_empty_reply() {
            counted_screen(false, Pending::EmptyReply);
        }

        #[test]
        fn a_counted_turn_corrects_the_announced_preview_on_an_empty_reply() {
            counted_screen(true, Pending::EmptyReply);
        }

        #[test]
        fn a_repeated_restore_keeps_the_hooked_input_with_the_held_turn() {
            counted_screen(false, Pending::RestoredAgain);
        }

        #[test]
        fn a_repeated_restore_keeps_the_correction_with_the_announced_turn() {
            counted_screen(true, Pending::RestoredAgain);
        }

        #[test]
        fn a_repeated_restore_after_timeout_keeps_the_pending_input() {
            counted_screen(false, Pending::RestoredAfterTimeout);
        }

        enum EarlierAnswer {
            OnDisk,
            AfterScreen,
            MatchesPreview,
            AcrossRestore,
        }

        fn earlier_answer(timing: EarlierAnswer) {
            use std::io::Write as _;
            let matches_preview = matches!(timing, EarlierAnswer::MatchesPreview);
            let held_answer = matches_preview || matches!(timing, EarlierAnswer::AfterScreen);
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let mut held = hold_look(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            if held_answer {
                append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Earlier request."}}));
                if matches_preview {
                    append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":"Earlier answer."}}));
                }
                eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
                held = next_look(&eng, held);
                if matches_preview {
                    eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
                    held = next_look(&eng, held);
                    assert_eq!(words_told(&eng), ["Earlier answer."]);
                }
            }
            let earlier = claude_answer("Earlier answer.");
            let unfinished = if matches!(timing, EarlierAnswer::AcrossRestore) {
                Some(unfinished_row(&record, earlier))
            } else {
                append(&record, earlier);
                None
            };
            if held_answer {
                held = next_look(&eng, held);
                if matches_preview {
                    eng.turn_clock(60_000);
                    held = next_look(&eng, held);
                }
                assert_eq!(words_told(&eng), ["Earlier answer."]);
            }
            let (steps, events) = turn_counts(&eng);
            claude_prompt(&eng);
            let held = pause_during_work(&eng, &work, held);
            restore_with_a_draft(&eng);
            let held = next_look(&eng, held);
            if let Some(mut file) = unfinished {
                writeln!(file).unwrap();
            }
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
            append(&record, claude_answer("Full answer."));
            show(&work, 2, &CLAUDE_IDLE.replace("Done.", "answer."));
            until("tail visible", 60, &|| visible(&eng, "answer.") && visible(&eng, "shortcuts"));
            let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
            assert_eq!(&words_told(&eng)[usize::from(held_answer)..], ["Full answer."]);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            assert_eq!(state_of(&eng), AgentState::Idle);
        }

        #[test]
        fn an_earlier_prompt_cannot_stand_in_for_the_running_turn() {
            earlier_answer(EarlierAnswer::OnDisk);
        }

        #[test]
        fn an_answer_that_lagged_its_screen_is_settled_before_the_next_prompt() {
            earlier_answer(EarlierAnswer::AfterScreen);
        }

        #[test]
        fn a_final_matching_the_preview_settles_before_the_next_prompt() {
            earlier_answer(EarlierAnswer::MatchesPreview);
        }

        #[test]
        fn a_crossing_earlier_answer_cannot_satisfy_a_hook_waiting_for_input() {
            earlier_answer(EarlierAnswer::AcrossRestore);
        }

        fn empty_answer(content: serde_json::Value) {
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            let (steps, events) = turn_counts(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            append(&record, claude_answer("Earlier answer."));
            eng.db.update_agent("site", BUILDER, |a| a.last_message = Some("Earlier answer.".into())).unwrap();
            pause_at_prompt(&eng);
            restore_with_a_draft(&eng);
            claude_prompt(&eng);
            append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[]}}));
            let held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Working);
            assert_eq!(turn_counts(&eng), (steps, events));
            append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":content}}));
            let held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Idle);
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
            eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
            let _done = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message, None);
            assert_eq!(events_of(&eng, EventKind::AgentIdle)[events].last_message, None);
        }

        #[test]
        fn an_empty_string_still_ends_the_turn() {
            empty_answer(serde_json::json!(""));
        }

        #[test]
        fn an_empty_content_array_still_ends_the_turn() {
            empty_answer(serde_json::json!([]));
        }
    }

    fn restore_during_work(late: bool) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        show(&work, 1, THINKING);
        until("work visible", 60, &|| visible(&eng, "Thinking"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: false }).unwrap();
        restore_with_a_draft(&eng);
        let mut held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        assert_eq!(turn_counts(&eng), (steps, events));
        let path = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        if !late {
            append(&path, claude_answer("First answer."));
        }
        show(&work, 2, &CLAUDE_IDLE.replace("Done.", "answer.").replace("❯ ", "❯ unfinished draft"));
        until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
        if late {
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events));
            append(&path, claude_answer("First answer."));
        }
        let held = next_look(&eng, next_look(&eng, held));
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["First answer."]);
        eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
        let _done = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("First answer."));
        assert_eq!(resume_receipt(&eng), None);
    }

    #[test]
    fn restoring_before_pause_acknowledgement_counts_the_running_turn_once() {
        restore_during_work(false);
    }

    #[test]
    fn restoring_before_pause_acknowledgement_keeps_the_running_turns_late_answer() {
        restore_during_work(true);
    }

    enum NextTurn {
        None,
        Finished,
        Working,
        Retry,
        Late,
        Image,
        ToolImage,
    }

    fn working_before_pause(next: NextTurn) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        show(&work, 1, THINKING);
        until("work visible", 60, &|| visible(&eng, "Thinking"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: false }).unwrap();
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        if !matches!(next, NextTurn::None) {
            for answer in ["An old answer.", "An older draft."] {
                append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Earlier."}}));
                append(&record, claude_answer(answer));
            }
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Start here."}}));
        }
        if matches!(next, NextTurn::ToolImage) {
            append(
                &record,
                serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use",
                "content":[{"type":"text","text":"Inspecting the picture."},{"type":"tool_use","id":"read","name":"Read","input":{}}]}}),
            );
        } else if !matches!(next, NextTurn::Late) {
            append(&record, claude_answer("First answer."));
        }
        show(&work, 2, &CLAUDE_IDLE.replace("Done.", "answer."));
        until("answer tail visible", 60, &|| visible(&eng, "answer.") && visible(&eng, "shortcuts"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
        assert_eq!(turn_counts(&eng), (steps, events));
        restore_with_a_draft(&eng);
        let mut held = held;
        if matches!(next, NextTurn::None) {
            let _done = next_look(&eng, next_look(&eng, held));
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            assert_eq!(words_told(&eng), ["First answer."]);
        } else {
            let image = serde_json::json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}});
            if matches!(next, NextTurn::ToolImage) {
                append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"read","content":[image]}]}}));
                append(&record, claude_answer("First answer."));
            }
            if !matches!(next, NextTurn::Image) {
                claude_prompt(&eng);
            }
            let mut frame = 3;
            if matches!(next, NextTurn::Working | NextTurn::Late) {
                show(&work, frame, THINKING);
                until("work visible", 60, &|| visible(&eng, "Thinking"));
                held = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Working);
                frame += 1;
            }
            show(&work, frame, &CLAUDE_IDLE.replace("Done.", "Second on screen."));
            until("second prompt visible", 60, &|| visible(&eng, "Second on screen.") && visible(&eng, "shortcuts"));
            if matches!(next, NextTurn::Late) {
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng).1, events);
                append(&record, claude_answer("First answer."));
            }
            let content = if matches!(next, NextTurn::Image) { serde_json::json!([image]) } else { serde_json::json!("Review this.") };
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":content}}));
            append(&record, claude_answer("Second answer."));
            if matches!(next, NextTurn::Retry) {
                refuse_saves(&eng);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps, events));
                allow_saves(eng.db.path());
            }
            let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
            assert_eq!(turn_counts(&eng), (steps + 2, events + 2));
            assert_eq!(words_told(&eng), ["First answer.", "Second answer."]);
            assert_eq!(state_of(&eng), AgentState::Idle);
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Second answer."));
        }
        assert_eq!(resume_receipt(&eng), None);
    }

    #[test]
    fn a_turn_already_working_before_pause_reads_its_whole_answer() {
        working_before_pause(NextTurn::None);
    }

    #[test]
    fn a_fast_second_turn_keeps_the_turn_finished_during_pause() {
        working_before_pause(NextTurn::Finished);
    }

    #[test]
    fn a_claude_image_prompt_after_restore_keeps_both_answers() {
        working_before_pause(NextTurn::Image);
    }

    #[test]
    fn a_claude_image_from_a_tool_started_before_restore_stays_with_its_request() {
        working_before_pause(NextTurn::ToolImage);
    }

    #[test]
    fn a_busy_second_turn_keeps_the_turn_finished_during_pause() {
        working_before_pause(NextTurn::Working);
    }

    #[test]
    fn a_refused_save_keeps_both_turns_across_pause() {
        working_before_pause(NextTurn::Retry);
    }

    #[test]
    fn both_answers_can_trail_the_pause_and_the_second_screen() {
        working_before_pause(NextTurn::Late);
    }

    #[derive(Clone, Copy)]
    enum Third {
        None,
        Working,
        AfterRefusal,
        Finished,
        BeforeRows,
        FinishesWithRows,
        Box,
    }

    enum Answers {
        Separate,
        Together,
        BeforeBytes,
        Partial,
        PartialAtTimeout,
        FirstWhilePaused,
        AfterBothScreens(Third),
    }

    fn consecutive_answers(announced: bool, timing: Answers, refused: bool) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
        let mut held = next_look(&eng, held);
        if announced {
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
            held = next_look(&eng, held);
        }
        let first = events + usize::from(announced);
        assert_eq!(turn_counts(&eng), (steps + 1, first));
        pause_at_prompt(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        if matches!(timing, Answers::FirstWhilePaused) {
            append(&record, claude_answer("First answer."));
        }
        let timeout = matches!(timing, Answers::PartialAtTimeout);
        if timeout {
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64 - 1);
        }
        restore_with_a_draft(&eng);
        if matches!(timing, Answers::BeforeBytes) {
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, first));
        }
        if matches!(timing, Answers::Separate | Answers::Together | Answers::BeforeBytes) {
            append(&record, claude_answer("First answer."));
        } else if matches!(timing, Answers::Partial | Answers::PartialAtTimeout) {
            use std::io::Write as _;
            let preview = eng.db.get_agent("site", BUILDER).unwrap().last_message;
            let mut file = unfinished_row(&record, claude_answer("First answer."));
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, first));
            if timeout {
                eng.turn_clock(1);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, first + 1));
                assert_eq!(events_of(&eng, EventKind::AgentIdle)[first].last_message, preview);
            }
            writeln!(file).unwrap();
        }
        let announced = announced || timeout;
        let first = events + usize::from(announced);
        claude_prompt(&eng);
        if matches!(timing, Answers::AfterBothScreens(_)) {
            show(&work, 1, THINKING);
            until("work visible", 60, &|| visible(&eng, "Thinking"));
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, first));
            show(&work, 2, &CLAUDE_IDLE.replace("Done.", "Second on screen."));
            until("second prompt visible", 60, &|| visible(&eng, "Second on screen.") && visible(&eng, "shortcuts"));
        }
        if refused {
            refuse_saves(&eng);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, first));
            allow_saves(eng.db.path());
        }
        if matches!(timing, Answers::AfterBothScreens(_)) {
            if !refused {
                held = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Idle);
                assert_eq!(turn_counts(&eng), (steps + 2, first));
            }
            if matches!(timing, Answers::AfterBothScreens(Third::BeforeRows | Third::FinishesWithRows)) {
                show(&work, 3, THINKING);
                until("third turn visible", 60, &|| visible(&eng, "Thinking"));
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 2, first));
                assert_eq!(state_of(&eng), AgentState::Working);
            }
            append(&record, claude_answer("First answer."));
            if matches!(timing, Answers::AfterBothScreens(Third::Box)) {
                eng.box_opened_seq.lock().unwrap().insert(key(), 42);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 2, first + 1));
                assert_eq!(eng.box_opened_seq.lock().unwrap().get(&key()), Some(&42));
            }
        }
        if matches!(timing, Answers::Separate) {
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, first + 1));
            assert_eq!(state_of(&eng), AgentState::Working);
            assert_eq!(events_of(&eng, EventKind::AgentIdle)[first].last_message.as_deref(), Some("First answer."));
        }
        append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
        append(&record, claude_answer("Second answer."));
        let three = matches!(timing, Answers::AfterBothScreens(Third::FinishesWithRows));
        if matches!(timing, Answers::AfterBothScreens(Third::AfterRefusal)) {
            let sql = refuse_second_event(&eng);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 2, first + 1));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Second answer."));
            sql.execute_batch("DROP TRIGGER refuse_second").unwrap();
        }
        if let Answers::AfterBothScreens(third @ (Third::Working | Third::AfterRefusal | Third::Finished | Third::FinishesWithRows)) = timing {
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"One more."}}));
            if matches!(third, Third::Finished | Third::FinishesWithRows) {
                append(&record, claude_answer("Third answer."));
                if three {
                    show(&work, 4, &CLAUDE_IDLE.replace("Done.", "Third on screen."));
                    until("third prompt visible", 60, &|| visible(&eng, "Third on screen.") && visible(&eng, "shortcuts"));
                }
            } else {
                show(&work, 3, THINKING);
                until("third turn visible", 60, &|| visible(&eng, "Thinking"));
            }
        }
        let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
        assert_eq!(turn_counts(&eng), (steps + 2 + u64::from(three), first + 2 + usize::from(three)));
        let idle = events_of(&eng, EventKind::AgentIdle);
        if three {
            assert_eq!(idle[first + 2].last_message.as_deref(), Some("Third answer."));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Third answer."));
        }
        assert_eq!(idle[first].last_message.as_deref(), Some("First answer."));
        assert_eq!(idle[first].payload["corrects"].as_u64(), announced.then_some(idle[events].seq));
        assert_eq!(idle[first + 1].last_message.as_deref(), Some("Second answer."));
        assert!(idle[first + 1].payload.get("corrects").is_none());
        let working = matches!(timing, Answers::AfterBothScreens(Third::Working | Third::BeforeRows | Third::AfterRefusal));
        assert_eq!(state_of(&eng), if working { AgentState::Working } else { AgentState::Idle });
        assert_eq!(resume_receipt(&eng), None);
    }

    #[test]
    fn idle_handoff_keeps_the_reply_after_a_held_answer() {
        consecutive_answers(false, Answers::BeforeBytes, false);
    }

    #[test]
    fn idle_handoff_keeps_the_reply_after_a_correction() {
        consecutive_answers(true, Answers::BeforeBytes, false);
    }

    fn refuse_second_event(eng: &ArmadaEngine) -> rusqlite::Connection {
        let sql = rusqlite::Connection::open(eng.db.path()).unwrap();
        sql.execute_batch("CREATE TRIGGER refuse_second BEFORE INSERT ON events WHEN NEW.last_message = 'Second answer.' BEGIN SELECT RAISE(ABORT, 'failed event'); END;").unwrap();
        sql
    }

    #[test]
    fn idle_handoff_retries_the_event_for_a_counted_screen_during_new_work() {
        consecutive_answers(false, Answers::AfterBothScreens(Third::AfterRefusal), false);
    }

    enum Following {
        SplitPrompt,
        SecondPause,
        PauseDuringSave,
        DrainDuringSave,
        PauseAfterScreen { announced: bool },
        Working,
        RefusedWorking,
        RefusedSave,
        RefusedEvent,
        Late,
        Expired,
    }

    fn following_request(timing: Following) {
        use std::io::Write as _;
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        let input = serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}});
        if matches!(timing, Following::PauseAfterScreen { .. }) {
            claude_prompt(&eng);
            append(&record, input.clone());
        }
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
        let held = next_look(&eng, held);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        show(&work, 1, &CLAUDE_IDLE.replace("❯ ", "❯ unfinished draft"));
        until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps + 1, events));
        append(&record, claude_answer("First answer."));
        let pending = if matches!(timing, Following::SplitPrompt) {
            Some(unfinished_row(&record, input.clone()))
        } else {
            claude_prompt(&eng);
            None
        };
        let mut held = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["First answer."]);
        let announced = matches!(timing, Following::PauseAfterScreen { announced: true });
        if matches!(timing, Following::Working | Following::RefusedWorking | Following::PauseAfterScreen { .. }) {
            show(&work, 2, THINKING);
            until("second turn visible", 60, &|| visible(&eng, "Thinking"));
            if matches!(timing, Following::RefusedWorking) {
                refuse_saves(&eng);
                held = next_look(&eng, held);
                allow_saves(eng.db.path());
                assert_eq!(state_of(&eng), AgentState::Idle);
            } else {
                held = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Working);
            }
            show(&work, 3, &CLAUDE_IDLE.replace("Done.", "Second on screen."));
            until("second screen finished", 60, &|| visible(&eng, "Second on screen.") && visible(&eng, "shortcuts"));
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 2, events + 1));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("● Second on screen."));
            if announced {
                eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
                held = next_look(&eng, held);
                assert_eq!(words_told(&eng), ["First answer.", "● Second on screen."]);
            }
            if matches!(timing, Following::PauseAfterScreen { .. }) {
                pause_at_prompt(&eng);
                restore_with_a_draft(&eng);
            }
        }
        let delayed = matches!(timing, Following::Late | Following::Expired);
        if delayed {
            eng.turn_clock(59_999);
        }
        if let Some(mut file) = pending {
            writeln!(file).unwrap();
        } else {
            append(&record, input);
        }
        if delayed {
            held = next_look(&eng, held);
            eng.turn_clock(59_999);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            if matches!(timing, Following::Expired) {
                assert!(eng.with_run(&key(), |m| m.claude_prompt.as_ref().unwrap().submissions < m.prompt.submissions));
                eng.turn_clock(1);
                let _done = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Idle);
                assert!(eng.with_run(&key(), |m| m.prompt.restore == Restore::None));
                assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
                assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("First answer."));
                return;
            }
        }
        if matches!(timing, Following::SecondPause) {
            pause_at_prompt(&eng);
        }
        append(&record, claude_answer("Second answer."));
        if matches!(timing, Following::PauseDuringSave | Following::DrainDuringSave) {
            eng.record_hold.hold(key());
            let reading = Release(&eng.record_hold);
            drop(held);
            assert!(eng.record_hold.reached(60));
            let state = if matches!(timing, Following::PauseDuringSave) { AgentState::Paused { acked: true } } else { AgentState::Draining { requested_at: 1, acked: true } };
            eng.db.update_agent("site", BUILDER, |a| a.state = state.clone()).unwrap();
            eng.look_hold.hold(key());
            held = Release(&eng.look_hold);
            drop(reading);
            assert!(eng.look_hold.reached(60));
            assert_eq!(state_of(&eng), state);
            assert_eq!(words_told(&eng), ["First answer."]);
            restore_with_a_draft(&eng);
        }
        if matches!(timing, Following::SecondPause) {
            restore_with_a_draft(&eng);
        }
        if matches!(timing, Following::RefusedSave) {
            refuse_saves(&eng);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            allow_saves(eng.db.path());
        }
        let busy = matches!(timing, Following::RefusedEvent);
        if busy {
            let sql = refuse_second_event(&eng);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 2, events + 1));
            assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Second answer."));
            sql.execute_batch("DROP TRIGGER refuse_second").unwrap();
            show(&work, 2, THINKING);
            until("third turn visible", 60, &|| visible(&eng, "Thinking"));
        }
        let _done = next_look(&eng, next_look(&eng, next_look(&eng, held)));
        assert_eq!(turn_counts(&eng), (steps + 2, events + 2 + usize::from(announced)));
        let idle = events_of(&eng, EventKind::AgentIdle);
        assert!(idle[events + 1].payload.get("corrects").is_none());
        if announced {
            assert_eq!(words_told(&eng), ["First answer.", "● Second on screen.", "Second answer."]);
            assert_eq!(idle[events + 2].payload["corrects"], idle[events + 1].seq);
        } else {
            assert_eq!(words_told(&eng), ["First answer.", "Second answer."]);
        }
        assert_eq!(state_of(&eng), if busy { AgentState::Working } else { AgentState::Idle });
        assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref(), Some("Second answer."));
        assert_eq!(resume_receipt(&eng), None);
    }

    #[test]
    fn idle_handoff_keeps_an_unfinished_prompt_after_the_first_answer() {
        following_request(Following::SplitPrompt);
    }

    #[test]
    fn idle_handoff_keeps_the_second_request_across_another_pause() {
        following_request(Following::SecondPause);
    }

    #[test]
    fn restore_watch_counts_the_reply_once_when_pause_wins_the_save() {
        following_request(Following::PauseDuringSave);
    }

    #[test]
    fn restore_watch_counts_the_reply_once_when_drain_wins_the_save() {
        following_request(Following::DrainDuringSave);
    }

    #[test]
    fn restore_watch_keeps_the_held_second_screen_across_another_pause() {
        following_request(Following::PauseAfterScreen { announced: false });
    }

    #[test]
    fn restore_watch_corrects_the_second_preview_across_another_pause() {
        following_request(Following::PauseAfterScreen { announced: true });
    }

    #[test]
    fn restore_watch_keeps_the_busy_screen_after_a_refused_working_save() {
        following_request(Following::RefusedWorking);
    }

    #[test]
    fn idle_handoff_keeps_the_prompt_boundary_when_work_becomes_visible() {
        following_request(Following::Working);
    }

    #[test]
    fn idle_handoff_retries_a_refused_second_save() {
        following_request(Following::RefusedSave);
    }

    #[test]
    fn idle_handoff_retries_only_the_second_event_during_new_work() {
        following_request(Following::RefusedEvent);
    }

    #[test]
    fn idle_handoff_extends_the_wait_when_the_second_prompt_arrives() {
        following_request(Following::Late);
    }

    #[test]
    fn idle_handoff_expires_without_counting_an_unanswered_prompt() {
        following_request(Following::Expired);
    }

    #[test]
    fn idle_handoff_commits_only_the_bytes_read_before_the_save() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        append(&record, claude_answer("First answer."));
        let end = record.metadata().unwrap().len();
        eng.record_hold.hold(key());
        let reading = Release(&eng.record_hold);
        drop(held);
        assert!(eng.record_hold.reached(60));
        append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Check again."}}));
        eng.look_hold.hold(key());
        let _done = Release(&eng.look_hold);
        drop(reading);
        assert!(eng.look_hold.reached(60));
        assert_eq!(words_told(&eng), ["First answer."]);
        assert_eq!(eng.with_run(&key(), |m| m.claude_prompt.as_ref().unwrap().file.as_ref().unwrap().2), end);
    }

    fn second_hook_before_first_reply(partial: bool) {
        use std::io::Write as _;
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
        let held = next_look(&eng, held);
        let preview = eng.db.get_agent("site", BUILDER).unwrap().last_message;
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        show(&work, 1, &CLAUDE_IDLE.replace("❯ ", "❯ unfinished draft"));
        until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
        let pending = partial.then(|| unfinished_row(&record, claude_answer("First answer.")));
        claude_prompt(&eng);
        eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64 - 1);
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps + 1, events));
        eng.turn_clock(1);
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(events_of(&eng, EventKind::AgentIdle)[events].last_message, preview);
        eng.turn_clock(60_000);
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        if let Some(mut row) = pending {
            writeln!(row).unwrap();
        } else {
            append(&record, claude_answer("First answer."));
        }
        append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
        append(&record, claude_answer("Second answer."));
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 2, events + 2));
        let second = &events_of(&eng, EventKind::AgentIdle)[events + 1];
        assert_eq!(second.last_message.as_deref(), Some("Second answer."));
        assert!(second.payload.get("corrects").is_none());
        assert_eq!(state_of(&eng), AgentState::Idle);
    }

    #[test]
    fn idle_handoff_keeps_the_second_hook_past_the_first_correction_deadline() {
        second_hook_before_first_reply(false);
    }

    #[test]
    fn idle_handoff_keeps_the_second_hook_when_a_partial_first_reply_expires() {
        second_hook_before_first_reply(true);
    }

    #[test]
    fn the_next_hook_cannot_take_a_held_answer() {
        consecutive_answers(false, Answers::Separate, false);
    }

    #[test]
    fn the_next_hook_cannot_take_a_correction() {
        consecutive_answers(true, Answers::Separate, false);
    }

    #[test]
    fn two_answers_can_land_before_the_first_look() {
        for announced in [false, true] {
            consecutive_answers(announced, Answers::Together, false);
        }
    }

    #[test]
    fn a_partial_reply_keeps_the_next_turn_after_a_held_preview() {
        consecutive_answers(false, Answers::Partial, false);
    }

    #[test]
    fn a_partial_reply_keeps_the_next_turn_after_an_announced_preview() {
        consecutive_answers(true, Answers::Partial, false);
    }

    #[test]
    fn a_partial_reply_keeps_the_original_deadline_and_the_next_turn() {
        consecutive_answers(false, Answers::PartialAtTimeout, false);
    }

    enum Interrupted {
        Held,
        Announced,
        MoreBytes,
    }

    fn interrupted_reply(timing: Interrupted) {
        use std::io::Write as _;
        let announced = matches!(timing, Interrupted::Announced);
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
        let mut held = next_look(&eng, held);
        let preview = eng.db.get_agent("site", BUILDER).unwrap().last_message;
        let delay = TURN_WORDS_WAIT.as_millis() as i64;
        if announced {
            eng.turn_clock(delay);
            held = next_look(&eng, held);
        }
        assert_eq!(turn_counts(&eng), (steps + 1, events + usize::from(announced)));
        pause_at_prompt(&eng);
        show(&work, 1, &CLAUDE_IDLE.replace("❯ ", "❯ unfinished draft"));
        until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
        if !announced {
            eng.turn_clock(delay - 1);
        }
        restore_with_a_draft(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        let mut file = unfinished_row(&record, claude_answer("First answer."));
        held = next_look(&eng, held);
        if !announced {
            eng.turn_clock(1);
            held = next_look(&eng, held);
        }
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(events_of(&eng, EventKind::AgentIdle)[events].last_message, preview);
        eng.turn_clock(59_999);
        if matches!(timing, Interrupted::MoreBytes) {
            write!(file, " ").unwrap();
        }
        drop(file);
        held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        eng.turn_clock(1_001);
        if matches!(timing, Interrupted::MoreBytes) {
            held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Working);
            eng.turn_clock(60_000);
        }
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert!(eng.with_run(&key(), |m| m.prompt.restore == Restore::None));
        let _done = next_look(&eng, held);
        assert_eq!(resume_receipt(&eng), None);
        assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message, preview);
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
    }

    #[test]
    fn an_interrupted_reply_expires_after_the_preview_falls_due_during_restore() {
        interrupted_reply(Interrupted::Held);
    }

    #[test]
    fn an_interrupted_reply_expires_after_a_preview_announced_before_restore() {
        interrupted_reply(Interrupted::Announced);
    }

    #[test]
    fn an_interrupted_reply_keeps_its_correction_while_the_row_grows() {
        interrupted_reply(Interrupted::MoreBytes);
    }

    enum BeforeTail {
        Settled,
        Corrected,
        Paused,
    }

    fn interrupted_tail(before: BeforeTail, grows: bool) {
        use std::io::Write as _;
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let mut held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        match before {
            BeforeTail::Settled => pause_at_prompt(&eng),
            BeforeTail::Corrected => {
                eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
                held = next_look(&eng, held);
                eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
                held = next_look(&eng, held);
                assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
                pause_at_prompt(&eng);
            }
            BeforeTail::Paused => {
                show(&work, 1, THINKING);
                until("work visible", 60, &|| visible(&eng, "Thinking"));
                held = next_look(&eng, held);
                assert_eq!(state_of(&eng), AgentState::Working);
                eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: false }).unwrap();
            }
        }
        show(&work, if matches!(before, BeforeTail::Paused) { 2 } else { 1 }, &CLAUDE_IDLE.replace("❯ ", "❯ unfinished draft"));
        until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
        if matches!(before, BeforeTail::Paused) {
            held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
            assert_eq!(turn_counts(&eng), (steps, events));
        }
        restore_with_a_draft(&eng);
        let answered = !matches!(before, BeforeTail::Settled);
        if answered {
            append(&record, claude_answer("First answer."));
        }
        let mut file = unfinished_row(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Second request."}}));
        held = next_look(&eng, held);
        let corrected = matches!(before, BeforeTail::Corrected);
        let counts = (steps + u64::from(answered), events + usize::from(answered) + usize::from(corrected));
        assert_eq!(turn_counts(&eng), counts);
        let last = eng.db.get_agent("site", BUILDER).unwrap().last_message;
        if answered {
            assert_eq!(last.as_deref(), Some("First answer."));
            let idle = events_of(&eng, EventKind::AgentIdle);
            assert_eq!(idle[counts.1 - 1].payload["corrects"].as_u64(), corrected.then_some(idle[events].seq));
        }
        eng.turn_clock(59_999);
        if grows {
            write!(file, " ").unwrap();
        }
        drop(file);
        held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        eng.turn_clock(1);
        if grows {
            held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Working);
            eng.turn_clock(59_999);
        }
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert!(eng.with_run(&key(), |m| m.prompt.restore == Restore::None));
        let _done = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), counts);
        assert_eq!(eng.db.get_agent("site", BUILDER).unwrap().last_message, last);
        assert_eq!(resume_receipt(&eng), None);
    }

    #[test]
    fn an_interrupted_tail_expires_at_a_settled_prompt() {
        interrupted_tail(BeforeTail::Settled, false);
    }

    #[test]
    fn an_interrupted_tail_waits_from_the_last_write_without_a_preview() {
        interrupted_tail(BeforeTail::Settled, true);
    }

    #[test]
    fn an_interrupted_tail_expires_after_the_previous_answer_corrects_its_preview() {
        interrupted_tail(BeforeTail::Corrected, false);
    }

    #[test]
    fn an_interrupted_tail_expires_after_counting_the_turn_that_finished_during_pause() {
        interrupted_tail(BeforeTail::Paused, false);
    }

    #[test]
    fn a_correction_and_a_new_prompt_survive_a_refused_save() {
        consecutive_answers(true, Answers::Separate, true);
    }

    #[test]
    fn an_answer_written_during_pause_completes_its_held_turn() {
        consecutive_answers(false, Answers::FirstWhilePaused, false);
    }

    #[test]
    fn an_answer_written_during_pause_corrects_its_announced_turn() {
        consecutive_answers(true, Answers::FirstWhilePaused, false);
    }

    #[test]
    fn two_screen_ends_keep_the_first_held_turn() {
        consecutive_answers(false, Answers::AfterBothScreens(Third::None), false);
    }

    #[test]
    fn two_screen_ends_keep_the_first_correction() {
        consecutive_answers(true, Answers::AfterBothScreens(Third::None), false);
    }

    #[test]
    fn refusing_the_second_screen_keeps_the_first_correction() {
        consecutive_answers(true, Answers::AfterBothScreens(Third::None), true);
    }

    #[test]
    fn a_third_prompt_cannot_move_the_first_two_answers() {
        consecutive_answers(false, Answers::AfterBothScreens(Third::Working), false);
    }

    #[test]
    fn a_third_prompt_cannot_move_the_first_correction() {
        consecutive_answers(true, Answers::AfterBothScreens(Third::Working), false);
    }

    #[test]
    fn a_third_answer_cannot_replace_the_second_answer() {
        consecutive_answers(false, Answers::AfterBothScreens(Third::Finished), false);
    }

    #[test]
    fn a_third_turn_cannot_flush_the_second_screen_before_the_first() {
        consecutive_answers(false, Answers::AfterBothScreens(Third::BeforeRows), false);
    }

    #[test]
    fn the_third_turn_keeps_its_answer_when_all_three_land_together() {
        consecutive_answers(false, Answers::AfterBothScreens(Third::FinishesWithRows), false);
    }

    #[test]
    fn a_late_first_answer_leaves_the_current_box_alone() {
        consecutive_answers(false, Answers::AfterBothScreens(Third::Box), false);
    }

    #[test]
    fn a_failed_claude_request_returns_to_its_draft() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec!["--bare".into()]);
        claude_record(&eng, &work, RECORDED);
        current(&eng, RECORDED);
        show(&work, 0, CLAUDE_IDLE);
        assert!(start(&eng, BUILDER).ok);
        until("Claude prompt", 60, &|| state_of(&eng) == AgentState::Idle);
        eng.hold_clock();
        let held = hold_look(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        append(&record, claude_answer("Earlier."));
        let before = turn_counts(&eng);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        person_input(&eng, 1, b"Review this.\r", vec![]);
        append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
        append(&record, serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":"Checking."}}));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        assert_eq!(turn_counts(&eng), before);
        append(&record, serde_json::json!({"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":"Request failed."}}));
        show(&work, 1, &CLAUDE_IDLE.replace("Done.", "Request failed.").replace("❯ ", "❯ unfinished draft"));
        until("draft visible", 60, &|| visible(&eng, "unfinished draft") && visible(&eng, "shortcuts"));
        eng.turn_clock(60_000);
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(state_of(&eng), AgentState::Idle);
        assert_eq!(resume_receipt(&eng), None);
        assert_eq!(turn_counts(&eng), (before.0 + 1, before.1 + 1));
        assert_eq!(words_told(&eng), ["Request failed."]);
    }

    #[test]
    fn a_row_that_started_one_byte_before_restore_is_old() {
        use std::io::Write as _;
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let before = turn_counts(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        let line = claude_answer("Earlier.").to_string();
        std::fs::write(&record, &line[..1]).unwrap();
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        let mut file = std::fs::OpenOptions::new().append(true).open(&record).unwrap();
        writeln!(file, "{}", &line[1..]).unwrap();
        let _done = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), before);
        assert_eq!(state_of(&eng), AgentState::Idle);
    }

    #[test]
    fn a_refused_save_keeps_the_new_pi_answer_for_retry() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, path) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        let (steps, events) = turn_counts(&eng);
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        person_input(&eng, 1, b"\x1b[A\r", vec![]);
        show(&work, 1, "\x1b[999;1HWorking…");
        until("Pi at work", 60, &|| visible(&eng, "Working"));
        let held = next_look(&eng, held);
        assert_eq!(state_of(&eng), AgentState::Working);
        append(&path, serde_json::json!({"type":"message","message":{"role":"assistant","content":"Finished."}}));
        show(&work, 2, "\x1b[999;1HFinished.\r\n> ");
        until("Pi back at the prompt", 60, &|| visible(&eng, "Finished.") && visible(&eng, ">"));
        refuse_saves(&eng);
        let held = next_look(&eng, held);
        assert_eq!(turn_counts(&eng), (steps, events));
        allow_saves(eng.db.path());
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
        assert_eq!(words_told(&eng), ["Finished."]);
        assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    }

    #[test]
    fn an_old_look_cannot_credit_a_replacement_with_the_same_conversation() {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, path) = pi_prompt(&eng, &dir);
        let held = hold_look(&eng);
        let before = turn_counts(&eng);
        let old = eng.ptys.get("site", BUILDER).unwrap();
        pause_at_prompt(&eng);
        restore_with_a_draft(&eng);
        let scraped = after_scrape(&eng, held);
        stop(&eng, BUILDER);
        // A replacement can now be read before its predecessor finishes.
        // Hold its own first look while the old one is still in flight.
        eng.look_hold.hold(key());
        let replacement = Release(&eng.look_hold);
        assert!(start(&eng, BUILDER).ok);
        let new = eng.ptys.get("site", BUILDER).unwrap();
        assert_ne!(old.pty_id, new.pty_id);
        assert!(eng.look_hold.reached(10), "the old terminal blocked its replacement");
        pi_answer(&eng, &work, &path);
        drop(scraped);
        assert_eq!(turn_counts(&eng), before);
        let _next = next_look(&eng, replacement);
        // The new terminal announced its own prompt. It did not finish
        // the old terminal's pending turn.
        assert_eq!(turn_counts(&eng), (before.0, before.1 + 1));
        assert_eq!(eng.pending_stage2_verify.lock().unwrap()[&key()].pty_id, new.pty_id);
    }

    fn give_all(eng: &Arc<ArmadaEngine>) {
        let said = hook(eng, serde_json::json!({ "hook_event_name": "PostToolUse", "tool_name": "Bash" }));
        assert!(said.is_some(), "expected pending inbox item for hook delivery");
        eng.request_answered(true);
    }

    fn send_from_sam(eng: &Arc<ArmadaEngine>, text: &str) -> String {
        let req = Request::Send {
            selector: TargetSelector { tree_id: "site".into(), handles: vec![BUILDER.into()], ..Default::default() },
            text: text.into(),
            envelope: sam(),
            pin: false,
            place: None,
            about: None,
            files: Vec::new(),
            reply_to: None,
        };
        let reply = ask(eng, &person("sam"), req);
        assert!(reply.ok, "{:?}", reply.error);
        let Some(ResponseData::Receipts(receipts)) = reply.data else { panic!("no receipts") };
        receipts[0].msg_id.clone()
    }

    fn thread_bodies(eng: &Arc<ArmadaEngine>, thread: &str) -> Vec<(String, bool)> {
        let reply = ask(eng, &person("sam"), Request::AgentMessages { tree_id: "site".into(), handle: BUILDER.into(), before: None, limit: 50 });
        assert!(reply.ok, "{:?}", reply.error);
        let Some(ResponseData::AgentMessages(page)) = reply.data else { panic!("no messages") };
        page.messages.into_iter().filter(|m| m.thread == thread).map(|m| (m.text, m.last_words)).collect()
    }

    #[derive(Clone, Copy)]
    enum Boundary {
        Input,
        Working,
        Exit,
    }

    fn retire_codex_preview(boundary: Boundary) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let (work, _record) = codex_at_its_prompt(&eng, &dir);
        eng.hold_clock();
        show(&work, 1, CODEX_WORKING);
        until("Codex working", 60, &|| state_of(&eng) == AgentState::Working);
        let held = hold_look(&eng);
        let give = || {
            let road = olo_armada_proto::DeliveryRoad::Typed;
            let items = eng.db.take_kept("site", BUILDER, road, |_| true).unwrap();
            assert!(!items.is_empty());
            eng.given("site", BUILDER, road, &items);
        };
        eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
        let message = send_from_sam(&eng, "Check the build.");
        give();
        let mut agent = eng.db.get_agent("site", BUILDER).unwrap();
        agent.state = AgentState::Idle;
        eng.tell_turn_end(&agent, &eng.turn_end(&agent));
        give();

        show(&work, 2, &format!("• On screen.\r\n{CODEX_AT_REST}"));
        until("Codex answer visible", 60, &|| visible(&eng, "On screen.") && visible(&eng, "Ask Codex"));
        let held = next_look(&eng, held);
        eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
        let held = next_look(&eng, held);
        let event = events_of(&eng, EventKind::AgentIdle).pop().unwrap();
        let shown = thread_bodies(&eng, &message);
        assert_eq!(shown, [("Check the build.".to_owned(), false), ("On screen.".to_owned(), true)]);
        match boundary {
            Boundary::Input => person_input(&eng, 1, b"Next question.\r", vec![]),
            Boundary::Working => {
                show(&work, 3, CODEX_WORKING);
                until("Codex working again", 60, &|| visible(&eng, "Working"));
            }
            Boundary::Exit => ends_by_itself(&eng),
        }
        let _next = if matches!(boundary, Boundary::Exit) {
            drop(held);
            until("Codex exit", 60, &|| !events_of(&eng, EventKind::AgentExited).is_empty());
            None
        } else {
            Some(next_look(&eng, held))
        };
        // A correction for the abandoned screen must no longer be
        // able to change the person's thread.
        agent.last_message = Some("A later answer.".to_owned());
        eng.last_words_came(&agent, event.seq);
        assert_eq!(thread_bodies(&eng, &message), shown);
    }

    #[test]
    fn a_codex_preview_retires_on_new_input() {
        retire_codex_preview(Boundary::Input);
    }

    #[test]
    fn a_codex_preview_retires_when_work_resumes() {
        retire_codex_preview(Boundary::Working);
    }

    #[test]
    fn a_codex_preview_retires_on_exit() {
        retire_codex_preview(Boundary::Exit);
    }

    fn owed_build_answer(eng: &Arc<ArmadaEngine>) -> String {
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
        let message = send_from_sam(eng, "Check the build.");
        give_all(eng);
        let mut at_rest = eng.db.get_agent("site", BUILDER).unwrap();
        (at_rest.state, at_rest.last_message) = (AgentState::Idle, Some("Noted.".into()));
        eng.tell_turn_end(&at_rest, &eng.turn_end(&at_rest));
        give_all(eng);
        message
    }

    fn answer_during_pause(flushed: bool) {
        let (eng, dir) = test_engine();
        let _stop = StopFixture(&eng);
        let work = claude_at_rest(&eng, &dir);
        let held = hold_look(&eng);
        let message = owed_build_answer(&eng);
        let (steps, events) = turn_counts(&eng);
        let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
        append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Check the build."}}));
        if flushed {
            append(&record, claude_answer("The build passed."));
        }
        eng.record_hold.hold(key());
        let reading = Release(&eng.record_hold);
        drop(held);
        assert!(eng.record_hold.reached(60));
        pause_at_prompt(&eng);
        eng.look_hold.hold(key());
        let held = Release(&eng.look_hold);
        drop(reading);
        assert!(eng.look_hold.reached(60));
        assert_eq!(state_of(&eng), AgentState::Paused { acked: true });
        assert_eq!(turn_counts(&eng), (steps + 1, events));
        restore_with_a_draft(&eng);
        if flushed {
            // The next request has no connection to Sam's message.
            claude_prompt(&eng);
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
            append(&record, claude_answer("Review complete."));
        } else {
            append(&record, claude_answer("The build passed."));
        }
        let _done = next_look(&eng, next_look(&eng, held));
        assert_eq!(turn_counts(&eng), (steps + 1 + u64::from(flushed), events + 1));
        let latest = if flushed { "Review complete." } else { "The build passed." };
        assert_eq!(words_told(&eng).last().map(String::as_str), Some(latest));
        assert_eq!(thread_bodies(&eng, &message), [("Check the build.".to_owned(), false), ("The build passed.".to_owned(), true)]);
    }

    #[test]
    fn a_pause_before_the_first_save_keeps_the_reply_owed_when_the_turn_ended() {
        answer_during_pause(false);
    }

    #[test]
    fn an_answer_flushed_before_pause_keeps_the_next_reply_out_of_its_thread() {
        answer_during_pause(true);
    }

    /// Overlapping Claude corrections after Restore update only the stand-in created by their own
    /// turn-end event: a second preview with no new debt must not discard turn 1's stand-in, and
    /// turn 1's late correction must never overwrite turn 2's stand-in.
    #[test]
    fn overlapping_claude_corrections_update_only_their_own_thread() {
        // The first turn already owes a reply. A second message may
        // need its own preview while the first correction is pending.
        for overlap in [false, true] {
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            let m1 = owed_build_answer(&eng);
            let m2 = overlap.then(|| {
                let message = send_from_sam(&eng, "Review this.");
                give_all(&eng);
                message
            });
            let (steps, events) = turn_counts(&eng);
            eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
            let mut held = next_look(&eng, held);
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            let ev1 = events_of(&eng, EventKind::AgentIdle).pop().unwrap();
            let (seq1, preview1) = (ev1.seq, ev1.last_message.unwrap());
            assert!(preview1.contains("Done."), "unexpected preview1: {preview1:?}");
            assert_eq!(thread_bodies(&eng, &m1), [("Check the build.".to_owned(), false), (preview1, true)]);

            if overlap {
                give_all(&eng);
            }
            pause_at_prompt(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            restore_with_a_draft(&eng);
            claude_prompt(&eng);
            show(&work, 1, THINKING);
            until("work visible", 60, &|| visible(&eng, "Thinking"));
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1), "after THINKING");
            show(&work, 2, &CLAUDE_IDLE.replace("Done.", "Second on screen."));
            until("second prompt visible", 60, &|| visible(&eng, "Second on screen.") && visible(&eng, "shortcuts"));
            held = next_look(&eng, held);
            assert_eq!(state_of(&eng), AgentState::Idle, "after Second on screen");
            assert_eq!(turn_counts(&eng), (steps + 2, events + 1), "after Second on screen");
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
            eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 2, events + 2), "after second preview due");
            let seq2 = events_of(&eng, EventKind::AgentIdle).last().unwrap().seq;
            assert_ne!(seq1, seq2);
            let second_preview = m2.as_ref().map(|id| thread_bodies(&eng, id));
            if let Some(second) = &second_preview {
                assert!(matches!(second.as_slice(), [_, (text, true)] if text.contains("Second on screen.")), "{second:?}");
            }

            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Check the build."}}));
            append(&record, claude_answer("First answer."));
            held = next_look(&eng, held);
            let ends = events_of(&eng, EventKind::AgentIdle);
            assert_eq!(ends.last().unwrap().payload["corrects"], seq1);
            assert_eq!(thread_bodies(&eng, &m1), [("Check the build.".to_owned(), false), ("First answer.".to_owned(), true)]);

            assert_eq!(m2.as_ref().map(|id| thread_bodies(&eng, id)), second_preview);
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
            append(&record, claude_answer("Second answer."));
            let _done = next_look(&eng, held);
            let ends = events_of(&eng, EventKind::AgentIdle);
            assert_eq!(ends.last().unwrap().payload["corrects"], seq2);
            assert_eq!(thread_bodies(&eng, &m1), [("Check the build.".to_owned(), false), ("First answer.".to_owned(), true)]);
            if let Some(id) = m2 {
                assert_eq!(thread_bodies(&eng, &id), [("Review this.".to_owned(), false), ("Second answer.".to_owned(), true)]);
            }
            assert_eq!(resume_receipt(&eng), None);
            let id = eng.db.get_agent("site", BUILDER).unwrap().agent_id;
            assert!(!eng.stood_in.lock().unwrap().contains_key(&id));
        }

        // Case B: a fresh message given during turn 1 gets its reminder on turn 1's preview, the
        // reminder is given before turn 2 ends, turn 2's preview creates the stand-in, then turn 1's
        // final arrives before turn 2's; turn 1's correction must never overwrite turn 2's stand-in.
        {
            let (eng, dir) = test_engine();
            let _stop = StopFixture(&eng);
            let work = claude_at_rest(&eng, &dir);
            let held = hold_look(&eng);
            eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Working).unwrap();
            let m1 = send_from_sam(&eng, "Did the build pass?");
            give_all(&eng);

            let (steps, events) = turn_counts(&eng);
            let mut held = next_look(&eng, held);
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
            held = next_look(&eng, held);
            assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
            let seq1 = events_of(&eng, EventKind::AgentIdle).last().unwrap().seq;
            // Turn 1 issued the reminder only, no stand-in yet.
            assert_eq!(thread_bodies(&eng, &m1), [("Did the build pass?".to_owned(), false)]);
            // Deliver turn 1's unanswered-reply reminder via the hook before Pause/Restore.
            give_all(&eng);

            pause_at_prompt(&eng);
            let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
            restore_with_a_draft(&eng);
            claude_prompt(&eng);
            show(&work, 1, THINKING);
            until("work visible", 60, &|| visible(&eng, "Thinking"));
            held = next_look(&eng, held);
            show(&work, 2, &CLAUDE_IDLE.replace("Done.", "Second on screen."));
            until("second prompt visible", 60, &|| visible(&eng, "Second on screen.") && visible(&eng, "shortcuts"));
            held = next_look(&eng, held);
            eng.turn_clock(TURN_WORDS_WAIT.as_millis() as i64);
            eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
            held = next_look(&eng, held);
            let ev2 = events_of(&eng, EventKind::AgentIdle).pop().unwrap();
            let (seq2, preview2) = (ev2.seq, ev2.last_message.unwrap());
            assert_ne!(seq1, seq2);
            assert!(preview2.contains("Second on screen."), "unexpected preview2: {preview2:?}");
            assert_eq!(thread_bodies(&eng, &m1), [("Did the build pass?".to_owned(), false), (preview2.clone(), true)]);

            // Flush ONLY turn 1's final first: must correct seq1 without touching turn 2's stand-in.
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Did the build pass?"}}));
            append(&record, claude_answer("First answer."));
            held = next_look(&eng, held);
            let ends = events_of(&eng, EventKind::AgentIdle);
            assert_eq!(ends.last().unwrap().payload["corrects"], seq1);
            assert_eq!(ends.last().unwrap().last_message.as_deref(), Some("First answer."));
            assert_eq!(thread_bodies(&eng, &m1), [("Did the build pass?".to_owned(), false), (preview2, true)]);

            // Now turn 2's final arrives and updates turn 2's stand-in, then clears tracking.
            append(&record, serde_json::json!({"type":"user","message":{"role":"user","content":"Review this."}}));
            append(&record, claude_answer("Second answer."));
            let _done = next_look(&eng, held);
            let ends = events_of(&eng, EventKind::AgentIdle);
            assert_eq!(ends.last().unwrap().payload["corrects"], seq2);
            assert_eq!(thread_bodies(&eng, &m1), [("Did the build pass?".to_owned(), false), ("Second answer.".to_owned(), true)]);
            assert_eq!(resume_receipt(&eng), None);
            let id = eng.db.get_agent("site", BUILDER).unwrap().agent_id;
            assert!(!eng.stood_in.lock().unwrap().contains_key(&id));
        }
    }
}

#[test]
fn claude_prompt_after_restore_counts_the_persons_turn() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = claude_at_rest(&eng, &dir);
    let held = hold_look(&eng);
    let (steps, events) = turn_counts(&eng);
    pause_at_prompt(&eng);
    restore_with_a_draft(&eng);
    assert_eq!(resume_receipt(&eng), None);
    hooked(&eng, &agent_caller(&eng, "site", BUILDER), CliKind::Claude, serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":"Review this."}));
    let record = crate::harness::claude_transcript(&eng.home_dir, &work.to_string_lossy(), RECORDED);
    let mut file = std::fs::OpenOptions::new().append(true).open(record).unwrap();
    std::io::Write::write_all(&mut file, b"{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":\"Finished.\"}}\n").unwrap();
    show(&work, 1, &CLAUDE_IDLE.replace("Done.", "Finished."));
    until("new Claude prompt", 60, &|| visible(&eng, "Finished.") && visible(&eng, "shortcuts"));
    let held = next_look(&eng, held);
    assert_eq!(resume_receipt(&eng), None);
    assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
    assert_eq!(words_told(&eng), ["Finished."]);
    let _next = next_look(&eng, held);
    assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
}

#[test]
fn an_idle_wake_can_finish_before_the_next_look_after_restore() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = claude_at_rest(&eng, &dir);
    let held = hold_look(&eng);
    let (steps, events) = turn_counts(&eng);
    pause_at_prompt(&eng);
    eng.with_run(&key(), |m| m.at_rest = true);
    let waiter = waiting_hook(&eng, agent_caller(&eng, "site", BUILDER));
    eng.tree_restore(&CallerContext::operator(), target(), Default::default(), None, None).unwrap();
    assert!(waiter.join().unwrap().is_some_and(|text| text.ends_with("Resume work.")));
    assert_eq!(resume_receipt(&eng), Some(olo_armada_proto::DeliveryRoad::IdleWake));
    show(&work, 1, &CLAUDE_IDLE.replace("Done.", "Finished."));
    until("new Claude prompt", 60, &|| visible(&eng, "Finished.") && visible(&eng, "shortcuts"));
    finish_screen_turn(&eng, held);
    assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
}

#[test]
fn a_delivery_during_an_idle_look_belongs_to_the_new_prompt() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    resumed_antigravity(&eng, &dir);
    eng.hold_clock();
    let held = hold_look(&eng);
    let (steps, events) = turn_counts(&eng);
    // Force a fresh screen read even though the prompt has not moved.
    eng.db.update_agent("site", BUILDER, |_| {}).unwrap();
    let scraped = after_scrape(&eng, held);
    pause_at_prompt(&eng);
    restore_with_a_draft(&eng);
    deliver_before_look(&eng, scraped);
    assert_eq!(turn_counts(&eng), (steps + 1, events + 1));
}

#[test]
fn a_refused_paste_during_restore_does_not_start_a_turn() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, _) = codex_at_its_prompt(&eng, &dir);
    eng.hold_clock();
    let held = hold_look(&eng);
    let before = turn_counts(&eng);
    pause_at_prompt(&eng);
    eng.typing_hold.hold(key());
    let typing = Release(&eng.typing_hold);
    let other = eng.clone();
    let restore = std::thread::spawn(move || other.tree_restore(&CallerContext::operator(), target(), Default::default(), None, None));
    assert!(eng.typing_hold.reached(60));
    let sess = eng.ptys.get("site", BUILDER).unwrap();
    sess.write_human_input(b"x".to_vec()).unwrap();
    eng.persons_key(&sess);
    drop(typing);
    restore.join().unwrap().unwrap();
    until("key received", 60, &|| std::fs::read(work.join("keys")).unwrap_or_default() == b"x");
    assert_eq!(resume_receipt(&eng), None);
    let held = next_look(&eng, held);
    eng.turn_clock(3100);
    eng.persons_key(&sess);
    let _done = next_look(&eng, held);
    assert_eq!(turn_counts(&eng), before);
    assert_eq!(state_of(&eng), AgentState::Idle);
    assert_eq!(resume_receipt(&eng), None);
}

fn silent_screen_end(state: AgentState, during_save: bool) {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, record) = codex_at_its_prompt(&eng, &dir);
    tell(&record, &a_turn("t1", "First answer."));
    until("first answer", 60, &|| words_told(&eng) == ["First answer."]);
    let seq = events_of(&eng, EventKind::AgentIdle).last().unwrap().seq;
    let agent = || eng.db.get_agent("site", BUILDER).unwrap();
    let lead = eng.db.get_agent("site", "lead").unwrap();
    eng.db.set_wait_cursor(&lead.agent_id, &agent().agent_id, "site", seq - 1, true).unwrap();

    eng.hold_clock();
    show(&work, 1, CODEX_WORKING);
    until("second turn", 60, &|| state_of(&eng) == AgentState::Working);
    show(&work, 2, CODEX_AT_REST);
    until("prompt drawn", 60, &|| visible(&eng, "Ask Codex to do anything"));
    looked_at(&eng);
    let held = hold_look(&eng);
    let steps = agent().lineage.step_count;
    let hold = || eng.db.update_agent("site", BUILDER, |a| a.state = state.clone()).unwrap();
    let held = if during_save {
        eng.stage2_hold.hold(key());
        let checking = Release(&eng.stage2_hold);
        eng.turn_clock(3100);
        drop(held);
        assert!(eng.stage2_hold.reached(60));
        hold();
        eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
        eng.look_hold.hold(key());
        let next = Release(&eng.look_hold);
        drop(checking);
        assert!(eng.look_hold.reached(60));
        next
    } else {
        hold();
        eng.turn_clock(3100);
        eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
        next_look(&eng, held)
    };
    assert_eq!(agent().lineage.step_count, steps + 1);
    assert_eq!(events_of(&eng, EventKind::AgentIdle).last().unwrap().seq, seq);
    tell(&record, &a_turn("t2", "Second answer.")[1..]);
    let _done = next_look(&eng, next_look(&eng, held));
    assert_eq!(agent().last_message.as_deref(), Some("Second answer."));
    assert_eq!(agent().lineage.step_count, steps + 1);
    let request = Request::Wait { tree_id: "site".into(), handles: vec![BUILDER.into()], waits_for: vec![olo_armada_proto::WaitFor::Turn], timeout_secs: 1, peek: true };
    let Some(ResponseData::Waited(waited)) = ask(&eng, &agent_caller(&eng, "site", "lead"), request).data else { panic!("no wait reply") };
    let turns = waited.happenings.iter().map(|h| (h.seq, h.words.as_deref(), h.corrects)).collect::<Vec<_>>();
    assert_eq!(turns, [(seq, Some("First answer."), None)]);
    assert_eq!(events_of(&eng, EventKind::AgentIdle).last().unwrap().seq, seq);
}

#[test]
fn a_paused_screen_end_never_corrects_the_previous_turn() {
    silent_screen_end(AgentState::Paused { acked: false }, false);
}

#[test]
fn a_drain_during_a_screen_end_never_corrects_the_previous_turn() {
    silent_screen_end(AgentState::Draining { requested_at: 1, acked: false }, true);
}

#[test]
fn a_correction_uses_the_screen_event_even_if_another_event_came_later() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (record, seq) = codex_screen_answer(&eng, &dir);
    let held = hold_look(&eng);
    let agent = eng.db.get_agent("site", BUILDER).unwrap();
    eng.tell_turn_end(&agent, &eng.turn_end(&agent));
    let other = events_of(&eng, EventKind::AgentIdle).last().unwrap().seq;
    assert_ne!(seq, other);
    tell(&record, &a_turn("t1", "Late answer.")[1..]);
    let _done = next_look(&eng, held);
    let ends = events_of(&eng, EventKind::AgentIdle);
    assert_eq!(ends.last().unwrap().payload["corrects"], seq);
}

#[test]
fn stop_during_the_resume_notice_prevents_a_late_idle_event() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let record = resumed_antigravity(&eng, &dir);
    let held = hold_look(&eng);
    let before = events_of(&eng, EventKind::AgentIdle).len();
    let starts = eng.lock_conversation_starts();
    append_answer(&record);
    drop(held);
    until("turn saved before its notice", 60, &|| eng.db.get_agent("site", BUILDER).unwrap().last_message.as_deref() == Some("Done."));
    stop(&eng, BUILDER);
    drop(starts);
    until("the watcher parked after Stop", 60, &|| eng.monitor_at_rest.load(Ordering::Relaxed));
    assert_eq!(state_of(&eng), AgentState::Stopped);
    assert_eq!(unproven(&eng), 0);
    assert_eq!(events_of(&eng, EventKind::AgentIdle).len(), before);
}

#[test]
fn a_refused_turn_does_not_announce_an_unproven_resume() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let record = resumed_antigravity(&eng, &dir);
    let held = hold_look(&eng);
    let before = events_of(&eng, EventKind::AgentIdle).len();
    refuse_saves(&eng);
    append_answer(&record);
    let held = next_look(&eng, held);
    let early = unproven(&eng);
    assert_eq!(events_of(&eng, EventKind::AgentIdle).len(), before);
    allow_saves(eng.db.path());
    let _done = next_look(&eng, next_look(&eng, held));
    assert_eq!((early, unproven(&eng)), (0, 1));
    assert_eq!(events_of(&eng, EventKind::AgentIdle).len(), before + 1);
}

#[test]
fn a_refused_turn_does_not_publish_resume_verification() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (work, record) = codex_at_its_prompt(&eng, &dir);
    holds(&work, &record);
    let first = hold_look(&eng);
    let verified = || eng.db.get_agent("site", BUILDER).unwrap().lineage.resume_verified;
    assert!(!verified());
    eng.record_hold.hold(key());
    let reading = Release(&eng.record_hold);
    tell(&record, &a_turn("t1", "Done."));
    drop(first);
    assert!(eng.record_hold.reached(60));
    refuse_saves(&eng);
    eng.look_hold.hold(key());
    let held = Release(&eng.look_hold);
    drop(reading);
    assert!(eng.look_hold.reached(60));
    let early = verified();
    allow_saves(eng.db.path());
    let _done = next_look(&eng, held);
    assert_eq!((early, verified()), (false, true));
}

#[test]
fn a_refused_turn_does_not_count_as_two_clean_turns() {
    use crate::engine::codex_filter_handover::{Episode, Phase};
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let (_, record) = codex_at_its_prompt(&eng, &dir);
    let held = hold_look(&eng);
    let id = eng.db.get_agent("site", BUILDER).unwrap().agent_id;
    let episode = Episode {
        agent_id: id.clone(),
        phase: Phase::AwaitingSubstantiveWork,
        claimed_at_ms: 1,
        source_conversation_id: None,
        handover_msg_id: None,
        handover_turn_completed: false,
        independent_msg_id: None,
        saw_human_intervention: false,
        detail: None,
        stop_notice_emitted: false,
    };
    eng.db.set_meta(&format!("codex_filter_handover/site/{BUILDER}"), Some(&serde_json::to_string(&episode).unwrap())).unwrap();
    let completed = || eng.codex_filter_episode("site", BUILDER, &id).map(|ep| ep.handover_turn_completed);
    refuse_saves(&eng);
    tell(&record, &a_turn("t1", "Done."));
    let held = next_look(&eng, held);
    let early = completed();
    allow_saves(eng.db.path());
    let _done = next_look(&eng, next_look(&eng, held));
    assert_eq!((early, completed()), (Some(false), Some(true)));
}

fn target() -> TargetSelector {
    TargetSelector { tree_id: "site".into(), handles: vec![BUILDER.into()], ..Default::default() }
}

#[test]
fn a_paused_mismatch_waits_for_restore() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec!["--bare".into()]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    show(&work, 0, THINKING);
    assert!(start(&eng, BUILDER).ok);
    until("working", 60, &|| state_of(&eng) == AgentState::Working);
    let steps = || eng.db.get_agent("site", BUILDER).unwrap().lineage.step_count;
    let before = steps();
    eng.stage2_hold.hold(key());
    let checking = Release(&eng.stage2_hold);
    show(&work, 1, CLAUDE_IDLE);
    assert!(eng.stage2_hold.reached(60));
    // Keep the resume message behind the draft through the next look.
    eng.hold_clock();
    let caller = CallerContext::operator();
    eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
    eng.tree_drain(&caller, target(), true, 60, None).unwrap();
    eng.look_hold.hold(key());
    let held = Release(&eng.look_hold);
    drop(checking);
    assert!(eng.look_hold.reached(60));
    assert!(matches!(state_of(&eng), AgentState::Paused { .. }));
    assert!(events_of(&eng, EventKind::ResumeMismatch).is_empty());
    assert!(eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    eng.persons_key(&eng.ptys.get("site", BUILDER).unwrap());
    eng.tree_restore(&caller, target(), Default::default(), None, None).unwrap();
    let resumed = next_look(&eng, held);
    assert!(eng.person_typing(eng.with_run(&key(), |m| m.person_typed_at)));
    let after = state_of(&eng);
    assert!(matches!(after, AgentState::ResumeMismatch { .. }), "{after:?}");
    show(&work, 2, THINKING);
    until("working screen after the mismatch", 30, &|| visible(&eng, "Thinking"));
    let _done = next_look(&eng, resumed);
    assert_eq!(state_of(&eng), after);
    assert_eq!(events_of(&eng, EventKind::ResumeMismatch).len(), 1);
    assert!(!eng.pending_stage2_verify.lock().unwrap().contains_key(&key()));
    assert_eq!(steps(), before + 1);
}

fn permissions(eng: &ArmadaEngine, on: bool) {
    let reply = operator(
        eng,
        Request::AgentSetAssist { tree_id: "site".into(), handle: BUILDER.into(), auto_approve: None, keep_going: None, full_permissions: Some(on), keep_going_message: None, account_mcp: None },
    );
    assert!(reply.ok, "{reply:?}");
}

fn refused_replacement(swap: bool) {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    let work = with_fake_claude(&eng, &dir, SHOWS, Default::default(), vec![]);
    claude_record(&eng, &work, RECORDED);
    current(&eng, RECORDED);
    eng.db
        .update_agent("site", BUILDER, |a| {
            a.manifest.provider_account = Some("zoe".into());
            a.manifest.policy.full_permissions = swap;
        })
        .unwrap();
    show(&work, 0, CLAUDE_IDLE);
    assert!(start(&eng, BUILDER).ok);
    until("idle", 60, &|| state_of(&eng) == AgentState::Idle);
    if swap {
        eng.db.update_agent("site", BUILDER, |a| a.state = AgentState::Paused { acked: true }).unwrap();
    }
    let starts = events_of(&eng, EventKind::AgentStarted).len();
    eng.folder_hold.hold(key());
    std::thread::scope(|scope| {
        let held = Release(&eng.folder_hold);
        let restoring = if swap {
            Some(scope.spawn(|| eng.tree_restore(&CallerContext::operator(), target(), BTreeMap::from([("zoe".into(), "kim".into())]), None, None)))
        } else {
            permissions(&eng, true);
            None
        };
        assert!(eng.folder_hold.reached(60));
        assert!(eng.ptys.get("site", BUILDER).is_none());
        permissions(&eng, false);
        drop(held);
        if let Some(restoring) = restoring {
            assert_eq!(restoring.join().unwrap().unwrap_err().0, "agent_changed");
        } else {
            drop(eng.hold_run_queued("site", BUILDER, RunWork::Start));
        }
    });
    assert!(eng.ptys.get("site", BUILDER).is_none());
    let now = eng.db.get_agent("site", BUILDER).unwrap();
    assert!(!now.manifest.policy.full_permissions);
    assert_eq!(now.manifest.provider_account.as_deref(), Some("zoe"));
    assert_eq!(events_of(&eng, EventKind::AgentStarted).len(), starts);
    assert_eq!(now.state, AgentState::Stopped);
    assert!(start(&eng, BUILDER).ok);
}

#[test]
fn a_refused_rolling_replacement_leaves_the_agent_stopped() {
    refused_replacement(false);
}

#[test]
fn a_refused_swap_replacement_leaves_the_agent_stopped() {
    refused_replacement(true);
}

#[test]
fn a_refused_delayed_replacement_cannot_restore_the_dead_runs_idle_state() {
    let (eng, dir) = test_engine();
    let _stop = StopFixture(&eng);
    codex_at_its_prompt(&eng, &dir);
    // This run used the shared server, as a run carried over from an older daemon can.
    eng.db.update_agent("site", BUILDER, |a| a.lineage.started_with.as_mut().unwrap().own_server = false).unwrap();
    eng.hold_clock();
    eng.codex_server_hold_ms.store(3000, Ordering::Relaxed);
    eng.folder_hold.hold(key());
    let launching = Release(&eng.folder_hold);
    permissions(&eng, true);
    until("waiting for Codex", 60, &|| eng.start_waits.lock().unwrap().contains_key(&key()));
    assert_eq!(state_of(&eng), AgentState::Starting);
    assert!(eng.ptys.get("site", BUILDER).is_none());
    eng.turn_clock(3100);
    assert!(eng.folder_hold.reached(60));
    permissions(&eng, false);
    drop(launching);
    drop(eng.hold_run_queued("site", BUILDER, RunWork::Start));
    assert!(!eng.start_waits.lock().unwrap().contains_key(&key()));
    assert!(eng.ptys.get("site", BUILDER).is_none());
    assert_eq!(state_of(&eng), AgentState::Stopped);
}
