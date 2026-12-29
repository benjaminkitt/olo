use super::*;
use serde_json::json;

#[test]
#[ignore = "live: operator account list with a private peer and clock"]
fn the_account_list_distinguishes_a_previous_session_and_refuses_agent_access() {
    use crate::db::quota::{Account, Clock, Period, Sample, Source};
    let Some(root) = isolated_pool("provider_accounts::the_account_list_distinguishes_a_previous_session_and_refuses_agent_access", &["directory"]) else { return };
    let cli = CliKind::Codex;
    let (eng, _, _) = managed_engine(&root, cli);
    eng.hold_clock();
    let list_request = |revision: u32| {
        serde_json::from_value::<Request>(json!({"method":"provider_accounts",
        "params":{"revision":revision,"action":"list"}}))
        .expect("operator list request")
    };
    let request = || list_request(1);
    let operator = person("ana");
    assert!(ask(&eng, &operator, request()).ok);
    assert!(!ask(&eng, &operator, list_request(2)).ok);
    let mut guest = operator.clone();
    guest.user.as_mut().unwrap().auth_level = AuthLevel::ClaimedHandle { handle: "ana".into(), email: "".into() };
    assert!(!ask(&eng, &guest, request()).ok);
    eng.db.upsert_agent(&AgentManifest::minimal("t", "kim", cli, root.to_string_lossy())).unwrap();
    assert!(!ask(&eng, &agent_caller(&eng, "t", "kim"), request()).ok);
    let now = eng.clock_ms();
    let owner = Account { program: cli, id: "000000000000000b", generation: 4, sign_in: 2 };
    owner
        .observe(
            &eng.db,
            Clock { now, since: now - 60_000 },
            &["codex"],
            vec![Sample { period: Period::Week, remaining: 5.01, source: Source::Rollout, observed: now, bucket: "codex".into(), spawn: 1, reset: Some(now + 10_000) }],
            false,
        )
        .unwrap();
    for (id, remaining) in [("000000000000000c", 0.), ("000000000000000d", 80.)] {
        Account { id, ..owner }
            .observe(
                &eng.db,
                Clock { now, since: now - 60_000 },
                &["codex"],
                vec![Sample { period: Period::Week, remaining, source: Source::Native, observed: now, bucket: "codex".into(), spawn: 0, reset: Some(now + 10_000) }],
                false,
            )
            .unwrap();
    }
    let list = || {
        let reply = ask(&eng, &operator, request());
        assert!(reply.ok, "{:?}", reply.error);
        let data = serde_json::to_value(reply.data).unwrap();
        data["data"]["programs"].as_array().unwrap().iter().find(|p| p["cli"] == "codex").unwrap().clone()
    };
    let row = list();
    assert_eq!(row["generation"], 4);
    assert_eq!(row["refresh_after_ms"], 10_000, "the first reset changes standby eligibility");
    assert_eq!(row["accounts"][0]["active"], true);
    let spare = &row["accounts"][1];
    assert_eq!(spare["disabled"], true);
    assert_eq!(spare["reading"], "last_session");
    assert_eq!(spare["windows"][0]["remaining"], 5.01);
    assert_eq!(spare["windows"][0]["observed"], now);
    assert_eq!(spare["windows"][0]["reset"], now + 10_000);
    assert_eq!(spare["windows"][0]["source"], "rollout");
    assert_eq!(row["accounts"][2]["eligibility"], "limited");
    assert_eq!(row["accounts"][3]["eligibility"], "ready");
    eng.turn_clock(10_000);
    assert_eq!(list()["accounts"][1]["reading"], "unavailable");

    use crate::db::handoff::{Change, Run};
    let run = Run { tree: "t".into(), agent: eng.db.get_agent("t", "kim").unwrap().agent_id, spawn: 9, session: "private-conversation".into(), cwd: root.to_string_lossy().into_owned() };
    let change = Change::begin(&eng.db, Account { id: "000000000000000a", ..owner }, vec![run], vec![], eng.clock_ms(), crate::db::quota::Action::Pause).unwrap();
    eng.turn_clock(119_999);
    let before = list();
    assert_eq!(before["phase"], "pausing");
    assert_eq!(before["change_id"], change.id());
    assert_eq!(before["counts"]["missing"], 1);
    assert_eq!(before["waiting"], json!([{"tree":"t","handle":"kim"}]));
    assert_eq!(before["refresh_after_ms"], 1);
    assert_eq!(before["actions"], json!([]));
    eng.turn_clock(1);
    let after = list();
    assert_eq!(after["actions"], json!(["stop_now"]));
    assert!(after["refresh_after_ms"].is_null(), "the two-minute offer must not rearm");
    assert_eq!(after["waiting"], before["waiting"]);
    assert!(!after.to_string().contains("private-conversation"));
    assert_eq!(list(), after);
}

#[test]
#[ignore = "live: a private pool publishes before the daemon records its reply"]
fn a_published_directory_waits_for_the_exact_switch_receipt() {
    use crate::{
        db::{
            handoff::Change,
            quota::{Account, Action},
        },
        pool::managed::Version,
    };
    let Some(root) = isolated_pool("provider_accounts::a_published_directory_waits_for_the_exact_switch_receipt", &["published"]) else { return };
    let cli = CliKind::Codex;
    let (eng, _, _) = managed_engine(&root, cli);
    let owner = Account { program: cli, id: "000000000000000a", generation: 4, sign_in: 2 };
    let mut change = Change::begin(&eng.db, owner, vec![], vec![], eng.clock_ms(), Action::Stop).unwrap();
    let from = Version { id: owner.id.into(), sign_in: 2, revision: 2 };
    let to = Version { id: "000000000000000b".into(), sign_in: 2, revision: 3 };
    change.stage(&eng.db, from, to.clone()).unwrap();
    let row = || {
        let request = serde_json::from_value::<Request>(json!({"method":"provider_accounts","params":{"revision":1,"action":"list"}})).unwrap();
        let reply = ask(&eng, &person("ana"), request);
        let data = serde_json::to_value(reply.data).unwrap();
        data["data"]["programs"].as_array().unwrap().iter().find(|p| p["cli"] == "codex").unwrap().clone()
    };
    let before = row();
    assert_eq!(before["phase"], "switching");
    assert_eq!(before["fault"], false);
    assert_eq!(before["generation"], 4);
    assert_eq!(before["next_account"], to.id);
    assert_eq!(before["actions"], json!([]));
    change.accept_switch(&eng.db, Account { id: &to.id, generation: 5, ..owner }).unwrap();
    let after = row();
    assert_eq!(after["phase"], "starting");
    assert_eq!(after["generation"], 5);
    assert_eq!(after["accounts"][1]["active"], true);
}

fn operator_request(eng: &Arc<ArmadaEngine>, params: serde_json::Value) -> RpcReply {
    let request = serde_json::from_value(json!({"method":"provider_accounts", "params":params})).expect("provider command");
    ask(eng, &person("ana"), request)
}

#[test]
#[ignore = "live: an idle change with a private pool, stale preview and repeated confirmation"]
fn approval_cannot_change_a_different_account_or_publish_twice() {
    let Some(root) = isolated_pool("provider_accounts::approval_cannot_change_a_different_account_or_publish_twice", &["switch"]) else { return };
    let cli = CliKind::Claude;
    let (eng, _, _) = managed_engine(&root, cli);
    eng.db.upsert_tree(&serde_json::from_value(json!({"tree_id":"other","name":"Other","root_cwd":root,"owner_role_handle":"lead"})).unwrap()).unwrap();
    for (tree, handle, program) in [("t", "kim", cli), ("t", "sue", cli), ("other", "sam", CliKind::Pi)] {
        eng.db.upsert_agent(&AgentManifest::minimal(tree, handle, program, root.to_string_lossy())).unwrap();
    }
    let change = |id| operator_request(&eng, json!({"revision":1,"action":"change","cli":"claude","account":id}));
    let confirm = |id: &str, consent| operator_request(&eng, json!({"revision":1,"action":"confirm","cli":"claude","operation":id,"consent":consent}));
    let target = "000000000000000b";
    assert!(!change("000000000000000a").ok);
    let preview = || {
        let reply = change(target);
        assert!(reply.ok, "{:?}", reply.error);
        let body = serde_json::to_value(reply.data).unwrap();
        assert_eq!(body["data"]["generation"], 4);
        assert_eq!(body["data"]["next_account"], target);
        body["data"]["operation"].as_str().unwrap().to_owned()
    };
    let first = preview();
    assert!(!confirm(&first, false).ok);
    let second = preview();
    let wrong = serde_json::from_value(json!({"method":"provider_accounts","params":{
        "revision":1,"action":"confirm","cli":"claude","operation":second,"consent":true}}))
    .unwrap();
    assert!(!ask(&eng, &person("kim"), wrong).ok);
    assert!(!confirm(&first, true).ok);
    assert_eq!(eng.pool.roster(cli).unwrap().generation, 4);
    let pushes = eng.subscribe_push();
    let legacy = eng.with_quota_issues(vec![serde_json::from_value(json!({
        "cli":cli, "display_name":"Claude Code", "supports_pool":true, "use_token_pool":false,
        "cli_available":true, "direct_signed_in":false
    })).unwrap()]);
    let accepted = confirm(&second, true);
    assert!(accepted.ok, "{:?}", accepted.error);
    until("publication and receipt", 30, &|| {
        eng.pool.roster(cli).is_ok_and(|r| r.generation == 5 && r.active.as_deref() == Some(target)) && crate::db::handoff::Change::snapshot(&eng.db, cli).is_ok_and(|c| c.is_none())
    });
    assert!(!confirm(&second, true).ok);
    assert_eq!(eng.pool.roster(cli).unwrap().generation, 5);
    let events = |tree| eng.db.list_events_since(tree, 0, &[EventKind::DaemonNotice], 100).unwrap().into_iter()
        .filter(|ev| ev.payload["account_operation"].is_string()).collect::<Vec<_>>();
    until("Activity records the finished handoff", 30, &|| events("t").len() >= 3);
    let rows = events("t");
    assert_eq!(rows.len(), 3, "one transition per project, even with two agents");
    assert!(events("other").is_empty(), "Pi uses its own endpoints");
    let updates: Vec<_> = pushes.try_iter().filter_map(|p| match p {
        olo_armada_proto::ServerPush::ProvidersUpdated(rows) => Some(rows),
        _ => None,
    }).collect();
    assert!(!updates.is_empty(), "an open Providers tab must learn about the change");
    assert!(updates.iter().all(|rows| json!(rows) == json!(legacy)), "keep the directory out of legacy pushes");
    let steps: Vec<_> = rows.iter().map(|ev| &ev.payload["account_step"]["step"]).collect();
    assert_eq!(json!(steps), json!(["change_requested", "changed", "finished"]));
    assert!(!json!(rows).to_string().contains(target));
    let list = Request::ActivityList { tree_id: "t".into(), kinds: vec![], archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false };
    let Some(ResponseData::Activity(page)) = ask(&eng, &person("ana"), list).data else { panic!("no Activity") };
    assert!(rows.iter().all(|ev| page.items.iter().any(|item| item.seq == ev.seq)));
}

#[test]
#[ignore = "live: a private ownership peer and a stand-in agy asked its version"]
fn antigravity_changes_mode_on_its_own_word_and_says_why_it_did_not() {
    use serde_json::Value;
    use std::io::{BufRead, Write};
    let Some(root) = isolated_pool("provider_accounts::antigravity_changes_mode_on_its_own_word_and_says_why_it_did_not", &["changed", "refused", "unbegun", "pooled"]) else { return };
    let (state, home, run) = (root.join("state"), root.join("home"), root.join("run"));
    std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&run).unwrap();
    let socket = root.join("pool.sock");
    let temp = crate::temp::AccountTemp::find(&home, &state, None);
    let eng = ArmadaEngine::open_with(state, root.join("daemon.sock"), home, "sam".into(), run.clone(), run.join("olo-armada"), temp, crate::pool::PoolAt::Named(socket.clone())).unwrap();
    eng.ownership.no_other_clients.set(()).unwrap();
    eng.hold_clock();
    let case = std::env::var("OLO_TEST_POOL_HOST").unwrap();
    // (The "pooled" case is Codex, which Token Manager can serve. The stand-in below is its
    // program too: only Antigravity is asked its version.)
    let (cli, key) = if case == "pooled" { (CliKind::Codex, "codex") } else { (CliKind::Antigravity, "agy") };
    // agy 1.6.1 keeps `LINUX` beside other strings and its version
    // elsewhere. The stand-in answers `--version` with what `say` gives it.
    let agy = root.join("agy");
    let say = |answer: &str| {
        let next = root.join("agy.new");
        std::fs::write(&next, format!("#!/bin/sh\n[ \"$1\" = --version ] && {{ printf %s '{answer}'; exit 0; }}\nexit 1\n#\0LINUX\0amd64\0CORE\x001.6.1\n")).unwrap();
        std::fs::set_permissions(&next, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::rename(next, &agy).unwrap();
    };
    say("1.6.1\n");
    eng.agy_auth.override_cli(cli, agy.clone());
    let action = |params: Value| ask(&eng, &person("ana"), serde_json::from_value(json!({"method":"provider_accounts","params":params})).unwrap());
    let preview = || action(json!({"action":"mode","revision":1,"cli":cli,"target":"account_pool"}));
    if case == "refused" {
        // The private Token Manager socket has no listener yet.
        let reply = preview();
        assert_eq!(reply.error_code.as_deref(), Some(r#"mode_refused {"reason":"token_manager"}"#));
    }
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let (steps, received) = std::sync::mpsc::channel();
    let accounts = root.join("pool.accounts");
    let refuses = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let refuse = refuses.clone();
    std::thread::spawn(move || {
        // (Each program's ordinary mode: Codex's is Token Manager.)
        let (mut pending, mut generation, mut mode) = (Value::Null, 0, if key == "codex" { "token_pool" } else { "direct" });
        let mut watches = Vec::new();
        for mut peer in listener.incoming().flatten() {
            let mut line = String::new();
            if std::io::BufReader::new(&peer).read_line(&mut line).unwrap() == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            match req["do"].as_str().unwrap() {
                "watch" => {
                    watches.push(peer);
                    continue;
                }
                "view" => {
                    let mut view = json!({"version":3,"account_pool_revision":1});
                    if generation != 0 {
                        view["account_pool"] = json!({"revision":1,"held":{key: if pending.is_null() { "managed" } else { "unfinished" }}});
                    }
                    writeln!(peer, "{view}").unwrap();
                    continue;
                }
                "client" => {
                    let answer = if refuse.load(std::sync::atomic::Ordering::Relaxed) { json!({"error":"The pool is busy."}) } else { json!({"ok":true}) };
                    writeln!(peer, "{answer}").unwrap();
                    continue;
                }
                "ownership" => {}
                _ => continue,
            }
            let step = req["step"].as_str().unwrap();
            if step != "inspect" {
                steps.send(step.to_string()).unwrap();
            }
            match step {
                "begin" => {
                    std::fs::write(&accounts, b"private").unwrap();
                    generation = 1;
                    pending = req["operation"].clone();
                }
                "finish" => {
                    mode = "account_pool";
                    pending = Value::Null;
                }
                _ => {}
            }
            writeln!(
                peer,
                "{}",
                json!({"managed":"ok","provider":key,"revision":1,"mode":mode,
                "target":(!pending.is_null()).then_some("account_pool"),"generation":generation,"pending":pending,
                "proxy_ready":false,"busy":false})
            )
            .unwrap();
        }
    });
    let confirm = |operation: &str| action(json!({"action":"confirm","revision":1,"cli":cli,"operation":operation,"consent":true}));
    let row = || {
        let reply = action(json!({"action":"list","revision":1}));
        assert!(reply.ok, "{:?}", reply.error);
        let data = serde_json::to_value(reply.data).unwrap();
        data["data"]["programs"].as_array().unwrap().iter().find(|p| p["cli"] == json!(cli)).unwrap().clone()
    };
    let worker_ended = || until("the mode worker ends", 15, &|| row()["reason"] != "mode_change");
    if case == "pooled" {
        // Codex on Token Manager. Its program leaves the host between the preview and
        // Confirm, so the change to Account Pool ends before it begins.
        let switch = |enabled| ask(&eng, &CallerContext::operator(), Request::ProviderSetPoolEnabled { cli, enabled });
        assert!(switch(true).ok);
        let previewed = preview();
        let Some(ResponseData::ProviderPreview(plan)) = previewed.data else { panic!("Codex was refused: {:?} {:?}", previewed.error_code, previewed.error) };
        std::fs::remove_file(&agy).unwrap();
        assert!(confirm(&plan.operation).ok);
        worker_ended();
        let missing = json!({"at":eng.clock_ms(),"target":"account_pool","cause":{"reason":"missing"}});
        assert_eq!(row()["mode_failure"], missing);
        // A switch the pool refuses changed nothing, so the failure stands.
        refuses.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!switch(false).ok);
        assert_eq!(row()["mode_failure"], missing);
        // The switch to its own sign-in is a mode change that succeeded: the failed one
        // is said no more.
        refuses.store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(switch(false).ok);
        assert!(row()["mode_failure"].is_null(), "a failed change was still said after the sign-in mode changed");
        return;
    }
    if case == "changed" {
        say("1.6.1\n");
        let Some(ResponseData::ProviderPreview(plan)) = preview().data else { panic!("agy 1.6.1 was refused") };
        assert!(confirm(&plan.operation).ok);
        worker_ended();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["begin", "drain", "finish"]);
        let changed = row();
        assert_eq!(changed["mode"], "account_pool");
        assert!(changed["mode_failure"].is_null());
        return;
    }
    project(&eng, "site");
    eng.db.upsert_agent(&AgentManifest::minimal("site", "api", cli, root.to_string_lossy())).unwrap();
    let before = row();
    let older = "The sign-in mode didn’t change. Account Pool needs Antigravity 1.5.30 or later. This host has 1.5.21.";
    if case == "refused" {
        for (answer, code, text) in [
            ("1.5.21\n", r#"mode_refused {"reason":"older","needs":[1,5,30],"has":[1,5,21]}"#, older),
            ("1.6.1\n1.6.2\n", r#"mode_refused {"reason":"version"}"#, "The sign-in mode didn’t change. Armada couldn’t read the Antigravity version on this host."),
        ] {
            say(answer);
            let reply = preview();
            assert_eq!((reply.ok, reply.error_code.as_deref(), reply.error.as_deref()), (false, Some(code), Some(text)));
        }
        assert_eq!(row(), before, "a refused preview left a mark");
        return;
    }
    // Fit at the preview, older by the time the change is confirmed.
    say("1.6.1\n");
    let Some(ResponseData::ProviderPreview(plan)) = preview().data else { panic!("agy 1.6.1 was refused") };
    say("1.5.21\n");
    assert!(confirm(&plan.operation).ok);
    worker_ended();
    let failed = row();
    assert_eq!(failed["mode_failure"], json!({"at":eng.clock_ms(),"target":"account_pool","cause":{"reason":"older","needs":[1,5,30],"has":[1,5,21]}}));
    assert_eq!((&failed["mode"], &failed["phase"]), (&before["mode"], &before["phase"]));
    assert!(!eng.changing_mode(cli) && received.try_recv().is_err(), "a change that could not start began");
    let request = Request::ActivityList { tree_id: "site".into(), kinds: vec![], archived: false, before_seq: None, limit: 0, news_after: None, sort: None, skip: 0, counts: false };
    let Some(ResponseData::Activity(page)) = ask(&eng, &person("ana"), request).data else { panic!("no Activity") };
    assert_eq!(page.items.iter().filter(|i| i.line.ends_with(older)).count(), 1, "Activity did not say why");
    // The next preview is a new attempt. Nobody confirms it, so the preview itself has to
    // tell an open Providers tab that the failure is gone.
    say("1.6.1\n");
    let pushes = eng.subscribe_push();
    eng.with_quota_issues(vec![
        serde_json::from_value(json!({
            "cli":cli, "display_name":"Antigravity", "supports_pool":false, "use_token_pool":false,
            "cli_available":true, "direct_signed_in":true
        }))
        .unwrap(),
    ]);
    assert!(preview().ok);
    assert!(row()["mode_failure"].is_null(), "the last attempt's failure outlived a new preview");
    let told = pushes.try_iter().filter(|p| matches!(p, olo_armada_proto::ServerPush::ProvidersUpdated(_))).count();
    assert_eq!(told, 1, "a preview that cleared the failure told no open view");
    // A preview with nothing to clear tells nobody.
    assert!(preview().ok);
    assert_eq!(pushes.try_iter().filter(|p| matches!(p, olo_armada_proto::ServerPush::ProvidersUpdated(_))).count(), 0);
}
