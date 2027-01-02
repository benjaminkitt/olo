use super::*;
use crate::projects::test_host::{ask, comes_to_show, drawn_sized, drawn_until, serve, shows, status};
use olo_armada_proto::provider_accounts::{Command, REVISION};
use serde_json::json;

fn codex() -> ProviderConfigInfo {
    serde_json::from_value(json!({
        "cli":"codex","display_name":"Codex","supports_pool":true,"use_token_pool":false,
        "cli_available":true,"direct_signed_in":false
    })).unwrap()
}

#[test]
fn providers_keeps_the_stop_offer_in_a_quarter_tile_and_older_hosts_keep_sign_in() {
    let _lint = olo_kit::lint::Lint::new();
    let home = crate::test_dir::TestDir::new("providers");
    let sock_path = home.join("peer");
    let requests = serve(&sock_path, |request| match request {
        Request::ProviderAccounts(Command::List { revision: REVISION }) => {
            let snapshot = serde_json::from_value(json!({"revision":REVISION,"programs":[{
                "cli":"codex","mode":"account_pool","phase":"pausing","generation":2,"change_id":null,
                "counts":{"runs":4,"paused":3,"missing":1,"projects":1,"jobs":2,"pending":0,"saved":0,"stopped":0},
                "waiting":[{"tree":"tools","handle":"kim"}],"actions":["stop_now","retry"],"fault":false,"accounts":[]
            }]})).unwrap();
            Ok(ResponseData::ProviderAccounts(snapshot))
        }
        _ => Err(("unexpected".into(), String::new())),
    });
    let window = open_window(WindowOptions::new("Olo Agent Armada", 630., 350.), move |cx| {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(None, config, cx);
        let user = UserIdentity { handle: "ana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        app.status = Some(status(true));
        app.providers = vec![codex()];
        app.program_list.select_row(1);
        app.side_pane.show_rest();
        app.message(Msg::SelectTab(MainTab::TokenPool.index()), cx);
        app
    });
    ask(&window, |_, _| ());
    assert!(shows(&window, "Sign In…"));
    assert!(!shows(&window, "Stop Now…"));
    drawn_sized(&window, 1060., 680., |_| true);
    assert!(shows(&window, "Token Manager isn’t ready on this host."));
    ask(&window, |app, cx| {
        app.pool.running = true;
        cx.invalidate();
    });
    assert!(shows(&window, "Token Manager has no account to serve it with yet."));
    ask(&window, |app, cx| {
        app.status.as_mut().unwrap().account_pool_revision = Some(REVISION);
        app.message(Msg::SelectTab(MainTab::TokenPool.index()), cx);
    });
    assert!(comes_to_show(&window, "Stop Now…"), "a pending handoff must offer Stop Now");
    for (w, h) in [(1060., 680.), (630., 350.), (412., 690.), (1254., 226.), (MIN_WIDTH, MIN_HEIGHT)] {
        let (nodes, _) = drawn_sized(&window, w, h, |_| true);
        if h <= 350. {
            assert!(nodes.iter().any(|n| !n.offscreen && n.role == "ComboBox" && n.value.as_deref() == Some("Codex")),
                "{w} × {h} lost the selected program");
        }
        for words in ["3 of 4 paused", "Stop Now…"] {
            assert!(nodes.iter().any(|n| !n.offscreen && n.name.as_deref() == Some(words) && n.y + n.height <= h), "{w} × {h} lost {words}");
        }
        assert!(!shows(&window, "Sign In…"));
    }
    assert!(olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Retry") && !n.enabled),
        "Retry must name the operation that failed");
    assert_eq!(requests.try_iter().filter(|r| matches!(r, Request::ProviderAccounts(_))).count(), 1);
    window.close();
}

#[test]
fn clearing_one_pin_asks_for_a_new_preview_without_accepting_either_change() {
    use crate::{account_dialog::{Choice, review}, projects::test_host::WAIT};
    use olo_armada_proto::provider_accounts::Mode;
    let _lint = olo_kit::lint::Lint::new();
    let home = crate::test_dir::TestDir::new("approval");
    let sock_path = home.join("peer");
    let requests = serve(&sock_path, |request| match request {
        Request::ProviderAccounts(Command::ClearPin { .. }) => Ok(ResponseData::Ok),
        _ => Err(("busy".into(), "private peer text".into())),
    });
    let window = open_window(WindowOptions::new("Olo Agent Armada", 870., 600.), move |cx| {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(None, config, cx);
        let user = UserIdentity { handle: "ana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        app.status = Some(status(true));
        app.status.as_mut().unwrap().account_pool_revision = Some(REVISION);
        app
    });
    let (visit, to) = ask(&window, |app, cx| (app.connect_generation, cx.messenger()));
    let missing_target = serde_json::from_value(json!({
        "revision":REVISION,"cli":"codex","action":"mode","operation":"partial","generation":2,"missing":0,"affected":[]
    })).unwrap();
    assert!(review(missing_target, None, None, visit, to).is_none());
    let card = ask(&window, |app, cx| {
        let preview = serde_json::from_value(json!({
            "revision":REVISION,"cli":"codex","action":"mode","operation":"first","generation":2,"target":"account_pool","missing":0,
            "affected":[
                {"tree":"studio","handle":"kim","running":true,"jobs":["Check docs"],"conflicts":["pin"]},
                {"tree":"tools","handle":"kim","running":true,"jobs":[],"conflicts":["pin"]}
            ]
        })).unwrap();
        review(preview, None, None, app.connect_generation, cx.messenger()).unwrap()
    });
    ask(&card, |dialog, cx| {
        dialog.message(Choice::Accept, cx);
        dialog.message(Choice::Clear("tools".into(), "kim".into()), cx);
    });
    assert!(shows(&card, "Clear Pin"));
    card.update(|dialog, cx| dialog.message(Choice::Clear("studio".into(), "kim".into()), cx));
    assert!(matches!(requests.recv_timeout(WAIT).unwrap(), Request::ProviderAccounts(Command::ClearPin {
        cli: CliKind::Codex, tree, handle, operation, ..
    }) if tree=="studio" && handle=="kim" && operation=="first"));
    assert!(matches!(requests.recv_timeout(WAIT).unwrap(), Request::ProviderAccounts(Command::Mode {
        cli: CliKind::Codex, target: Mode::AccountPool, ..
    })));
    window.close();
}

/// The way back to Token Manager needs no account there. The person reads what agents
/// will use before choosing Change Mode, and only where no account waits.
#[test]
fn a_change_to_token_manager_without_an_account_says_what_agents_will_use() {
    use crate::{
        projects::test_host::WAIT,
        provider_accounts::{Event, event},
    };
    use olo_armada_proto::provider_accounts::Mode;
    // (The words are compared as English says them.)
    if !crate::projects::test_host::alone_in("en", "account_tests::a_change_to_token_manager_without_an_account_says_what_agents_will_use") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let home = crate::test_dir::TestDir::new("return-preview");
    let sock_path = home.join("peer");
    let _requests = serve(&sock_path, |request| match request {
        Request::ProviderAccounts(Command::Mode { cli, target, .. }) => Ok(ResponseData::ProviderPreview(
            serde_json::from_value(json!({
                "revision":REVISION,"cli":cli,"action":"mode","operation":"first","generation":2,"target":target,"missing":0,"affected":[]
            }))
            .unwrap(),
        )),
        _ => Err(("unexpected".into(), String::new())),
    });
    let window = open_window(WindowOptions::new("Olo Agent Armada", 870., 600.), move |cx| {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(None, config, cx);
        let user = UserIdentity { handle: "ana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        app.status = Some(status(true));
        app.status.as_mut().unwrap().account_pool_revision = Some(REVISION);
        // Codex has an account there that is turned off. Claude Code has none.
        app.pool.running = true;
        app.pool.accounts = vec![serde_json::from_value(json!({"id":"a1","provider":"codex","label":"Work","enabled":false,"priority":0,"status":"paused"})).unwrap()];
        app
    });
    let said = |cli: CliKind, target: Mode| {
        ask(&window, move |app, cx| {
            let visit = app.connect_generation;
            app.message(event(Event::Request(visit, Command::Mode { revision: REVISION, cli, target })), cx);
        });
        let title = format!("Change how {} signs in?", cli.display_name());
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let title = title.clone();
            let drawn = olo_kit::ask_windows(WAIT, move |cx| {
                if cx.window_title().as_ref() != title.as_str() {
                    return None;
                }
                let words: Vec<_> = olo_kit::agent::tree(cx).nodes.into_iter().filter_map(|n| n.name).collect();
                words.iter().any(|w| w == "Change Mode").then(|| {
                    cx.close_window();
                    words
                })
            });
            if let Some(words) = drawn.into_iter().next() {
                return words.into_iter().filter(|w| w.starts_with("Token Manager has no")).collect::<Vec<_>>();
            }
            assert!(std::time::Instant::now() < deadline, "the confirmation never showed");
        }
    };
    let back = [said(CliKind::Claude, Mode::TokenPool), said(CliKind::Codex, Mode::TokenPool), said(CliKind::Claude, Mode::AccountPool)];
    window.close();
    let none: Vec<String> = Vec::new();
    assert_eq!(back, [vec!["Token Manager has no Claude account on this host. Until you add one, agents use Claude Code’s own sign-in.".to_owned()], none.clone(), none]);
}

const FAILED_AT: i64 = 1_797_000_000_000;
const UNCHANGED: &str = "The sign-in mode didn’t change.";

fn older() -> serde_json::Value {
    json!({"reason":"older","needs":[1,5,30],"has":[1,5,21]})
}

/// The line under the table for a change to Account Pool that an older Antigravity stopped.
fn older_antigravity() -> String {
    format!("Antigravity · {UNCHANGED} Account Pool needs Antigravity 1.5.30 or later. This host has 1.5.21. {}", crate::provider_accounts::time(FAILED_AT))
}

/// What `program`'s row in the programs' table says, its cells in a line.
fn row_of(window: &olo_kit::WindowHandle<ArmadaApp>, program: &str) -> String {
    olo_kit::lint::nodes(window).into_iter().filter(|n| n.role == "Row").filter_map(|n| n.name).find(|row| row.contains(program)).unwrap_or_default()
}

/// Providers on a host whose `provider` has a confirmed mode change that didn't start,
/// until `failed` is cleared. The host refuses a mode preview with a cause this app
/// doesn't know.
fn window_with_a_change_that_did_not_start(
    name: &str,
    provider: serde_json::Value,
    cause: serde_json::Value,
    agents: &[&str],
    pool: Option<serde_json::Value>,
) -> (olo_kit::WindowHandle<ArmadaApp>, Arc<std::sync::atomic::AtomicBool>, crate::test_dir::TestDir, std::sync::mpsc::Sender<()>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let home = crate::test_dir::TestDir::new(name);
    let sock_path = home.join("peer");
    let provider: ProviderConfigInfo = serde_json::from_value(provider).unwrap();
    let cli = provider.cli;
    let mode = if provider.use_token_pool { "token_pool" } else { "direct" };
    let failed = Arc::new(AtomicBool::new(true));
    let (finish, checks) = std::sync::mpsc::channel();
    let _requests = serve(&sock_path, {
        let failed = failed.clone();
        let checks = std::sync::Mutex::new(checks);
        move |request| match request {
            Request::ProviderAccounts(Command::List { revision: REVISION }) => {
                let mut program = json!({
                    "cli":cli,"mode":mode,"phase":"ready","generation":null,"change_id":null,
                    "counts":{"runs":0,"paused":0,"missing":0,"projects":0,"jobs":0,"pending":0,"saved":0,"stopped":0},
                    "waiting":[],"actions":["mode"],"fault":false,"accounts":[]
                });
                if failed.load(Ordering::Relaxed) {
                    program["mode_failure"] = json!({"at":FAILED_AT,"target":"account_pool","cause":cause});
                }
                Ok(ResponseData::ProviderAccounts(serde_json::from_value(json!({"revision":REVISION,"programs":[program]})).unwrap()))
            }
            // A cause a later daemon names reads as the general one.
            Request::ProviderAccounts(Command::Mode { .. }) => {
                checks.lock().unwrap().recv_timeout(std::time::Duration::from_secs(10)).unwrap();
                Err((r#"mode_refused {"reason":"not known yet"}"#.into(), "private peer text".into()))
            }
            _ => Err(("unexpected".into(), String::new())),
        }
    });
    let agents: Vec<AgentView> = agents
        .iter()
        .map(|handle| serde_json::from_value(json!({ "agent_id": handle, "handle": handle, "tree_id": "t", "cli": cli, "cwd": "/var/tmp", "state": AgentState::Idle, "updated_at": 0 })).unwrap())
        .collect();
    let window = open_window(WindowOptions::new("Olo Agent Armada", 1060., 680.), move |cx| {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(None, config, cx);
        let user = UserIdentity { handle: "ana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        app.status = Some(status(true));
        app.status.as_mut().unwrap().account_pool_revision = Some(REVISION);
        app.providers = vec![provider];
        app.agents = agents;
        if let Some(account) = pool {
            app.pool.accounts.push(serde_json::from_value(account).unwrap());
        }
        app.program_list.select_row(crate::providers::PROGRAMS.iter().position(|&p| p == cli).unwrap());
        app.side_pane.show_rest();
        app.message(Msg::SelectTab(MainTab::TokenPool.index()), cx);
        app
    });
    (window, failed, home, finish)
}

#[test]
fn a_mode_change_that_did_not_start_is_said_until_the_host_clears_it() {
    use crate::provider_accounts::{Event, event};
    use olo_armada_proto::provider_accounts::Mode;
    use std::sync::atomic::Ordering;
    // (The words are compared as English says them.)
    if !crate::projects::test_host::alone_in("en", "account_tests::a_mode_change_that_did_not_start_is_said_until_the_host_clears_it") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let cli = CliKind::Antigravity;
    let signed_in = json!({
        "cli":cli,"display_name":"Antigravity","supports_pool":false,"use_token_pool":false,
        "cli_available":true,"direct_signed_in":true,"direct_email":"zoe@example.test"
    });
    let (window, failed, _home, finish) = window_with_a_change_that_did_not_start("mode-unchanged", signed_in, older(), &[], None);
    let under = older_antigravity();
    assert!(comes_to_show(&window, &under), "the program's fault and its time under the table");
    let row = row_of(&window, "Antigravity");
    assert!(row.contains("Mode unchanged") && !row.contains("Ready"), "the row says it in place of its status: {row}");
    assert_eq!(ask(&window, |app, _| app.provider_faults().len()), 1, "the Providers tab counts it");
    assert_eq!(olo_kit::lint::nodes(&window).iter().filter(|n| n.name.as_deref() == Some(under.as_str())).count(), 1, "said once");
    let retry = move |app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>| {
        let visit = app.connect_generation;
        app.message(event(Event::Request(visit, Command::Mode { revision: REVISION, cli, target: Mode::AccountPool })), cx);
    };
    let refusal = format!("{UNCHANGED} Preview the change again.");
    ask(&window, retry);
    finish.send(()).unwrap();
    assert!(comes_to_show(&window, &refusal), "the refusal in the status line");
    assert!(shows(&window, &under), "a refused preview the host still keeps");
    // The host can take ten seconds to check the program's version.
    ask(&window, retry);
    let row = row_of(&window, "Antigravity");
    let stale = shows(&window, &refusal) || shows(&window, &under);
    let faults = ask(&window, |app, _| app.provider_faults().len());
    finish.send(()).unwrap();
    assert!(row.contains("Checking change…") && !stale && faults == 0, "during the version check: {row}, stale refusal {stale}, {faults} faults");
    assert!(comes_to_show(&window, &refusal));
    // A preview elsewhere cleared the host's record. Its push alone must clear the window.
    failed.store(false, Ordering::Relaxed);
    ask(&window, |app, cx| {
        let push = olo_armada_proto::ServerPush::ProvidersUpdated(app.providers.clone());
        app.message(Msg::Push(Box::new(push)), cx);
    });
    let cleared = std::time::Instant::now() + crate::projects::test_host::WAIT;
    while shows(&window, &under) {
        assert!(std::time::Instant::now() < cleared, "the fault outlived the host's record of it");
        ask(&window, |_, _| ());
    }
    let row = row_of(&window, "Antigravity");
    assert!(row.contains("Ready") && !row.contains("Mode unchanged"), "the row's own status again: {row}");
    assert_eq!(ask(&window, |app, _| app.provider_faults().len()), 0);
    window.close();
}

#[test]
fn a_mode_change_that_did_not_start_leaves_the_sign_in_faults_as_they_are() {
    if !crate::projects::test_host::alone_in("en", "account_tests::a_mode_change_that_did_not_start_leaves_the_sign_in_faults_as_they_are") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let under = older_antigravity();
    let unsigned = json!({
        "cli":CliKind::Antigravity,"display_name":"Antigravity","supports_pool":false,"use_token_pool":false,
        "cli_available":true,"direct_signed_in":false
    });
    // (Every case is looked at before any is judged, so one run says all that is wrong.)
    let mut wrong = Vec::new();
    let mut check = |held: bool, what: &str| {
        if !held {
            wrong.push(what.to_owned());
        }
    };

    // Not signed in and used by no agent: no sign-in fault, so the row says the change.
    let (window, _failed, _home, _) = window_with_a_change_that_did_not_start("mode-unused", unsigned.clone(), older(), &[], None);
    assert!(comes_to_show(&window, &under));
    let row = row_of(&window, "Antigravity");
    check(row.contains("Mode unchanged"), "unused and unsigned: the row doesn't say the change");
    check(!row.contains("Sign in needed") && !row.contains("Not signed in"), "unused and unsigned: the row reads as a sign-in fault");
    window.close();

    // Not signed in and used by an agent: the sign-in fault keeps the row and comes first
    // under the table, the change after it, and the tab counts the program once.
    let (window, _failed, _home, _) = window_with_a_change_that_did_not_start("mode-two-faults", unsigned, older(), &["lead"], None);
    let sign_in = "Antigravity isn’t signed in, and it’s used by lead: choose Sign In… under the list.";
    assert!(comes_to_show(&window, sign_in));
    let top = |words: &str| olo_kit::lint::nodes(&window).into_iter().find(|n| n.name.as_deref() == Some(words)).map(|n| n.y);
    check(top(&under).is_some(), "two faults: the change isn't said under the table");
    check(top(sign_in) < top(&under), "two faults: the sign-in fault doesn't come first");
    let row = row_of(&window, "Antigravity");
    check(row.contains("Sign in needed") && !row.contains("Mode unchanged"), "two faults: the row lost the sign-in fault's word");
    check(ask(&window, |app, _| app.provider_faults().len()) == 1, "two faults: the program isn't counted once");
    window.close();

    // Token Manager with an account that serves: the row is no sign-in fault.
    let pooled = json!({
        "cli":"codex","display_name":"Codex","supports_pool":true,"use_token_pool":true,
        "cli_available":true,"direct_signed_in":false
    });
    let account = json!({ "id": "a1", "provider": "codex", "label": "Work", "enabled": true, "priority": 0, "status": "healthy", "quota_remaining_pct": 80.0 });
    let (window, _failed, _home, _) = window_with_a_change_that_did_not_start("mode-pooled", pooled, json!({"reason":"busy"}), &["lead"], Some(account));
    let line = format!("Codex · {UNCHANGED} Another change was in progress. {}", crate::provider_accounts::time(FAILED_AT));
    assert!(comes_to_show(&window, &line));
    let row = row_of(&window, "Codex");
    check(row.contains("Mode unchanged"), "Token Manager: the row doesn't say the change");
    check(!row.contains("Its accounts are paused"), "Token Manager: the row says its accounts are paused");
    window.close();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const SAVE_AGAIN: &str = "The original files are still on this host. Retry the save.";

/// Providers on a host whose Antigravity is in Account Pool, its row what `row` holds
/// when the host is asked, in a window `width` wide.
fn account_pool_window(name: &str, row: Arc<std::sync::Mutex<serde_json::Value>>, width: f32) -> (olo_kit::WindowHandle<ArmadaApp>, crate::test_dir::TestDir) {
    let home = crate::test_dir::TestDir::new(name);
    let sock_path = home.join("peer");
    let _requests = serve(&sock_path, move |request| match request {
        Request::ProviderAccounts(Command::List { revision: REVISION }) => {
            let mut program = json!({
                "cli":"antigravity","mode":"account_pool","phase":"ready","generation":1,"change_id":null,
                "counts":{"runs":0,"paused":0,"missing":0,"projects":0,"jobs":0,"pending":0,"saved":0,"stopped":0},
                "waiting":[],"actions":["mode","add"],"fault":false,
                "accounts":[{"id":"a1","label":"zoe@example.test","active":true,"disabled":false,"sign_in":1,"revision":1,
                    "eligibility":"active","reading":"current","windows":[]}]
            });
            for (key, value) in row.lock().unwrap().as_object().unwrap() {
                program[key] = value.clone();
            }
            Ok(ResponseData::ProviderAccounts(serde_json::from_value(json!({"revision":REVISION,"programs":[program]})).unwrap()))
        }
        _ => Err(("unexpected".into(), String::new())),
    });
    let window = open_window(WindowOptions::new("Olo Agent Armada", width, 680.), move |cx| {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(None, config, cx);
        let user = UserIdentity { handle: "ana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        app.status = Some(status(true));
        app.status.as_mut().unwrap().account_pool_revision = Some(REVISION);
        app.providers = vec![
            serde_json::from_value(json!({
                "cli":"antigravity","display_name":"Antigravity","supports_pool":false,"use_token_pool":false,
                "cli_available":true,"direct_signed_in":true
            }))
            .unwrap(),
        ];
        app.program_list.select_row(crate::providers::PROGRAMS.iter().position(|&p| p == CliKind::Antigravity).unwrap());
        app.side_pane.show_rest();
        app.message(Msg::SelectTab(MainTab::TokenPool.index()), cx);
        app
    });
    (window, home)
}

#[test]
fn the_program_and_sign_in_keys_open_the_controls_on_the_page() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, home) = account_pool_window("provider-keys", Arc::new(std::sync::Mutex::new(json!({}))), 1060.);
    let open = |command: &'static str| {
        let opened = ask(&window, move |app, cx| app.command(command, cx));
        let field = olo_kit::lint::drawn(&window, |cx| {
            let field = olo_kit::menu::shown(cx).is_some();
            olo_kit::menu::put_away(cx);
            field
        });
        (opened, field)
    };
    drawn_sized(&window, 630., 350., |nodes| nodes.iter().any(account_row));
    let short = [open("providers.program"), open("providers.mode")];
    drawn_sized(&window, 1060., 680., |nodes| nodes.iter().any(account_row));
    // The tall page shows the table, so Program still uses View.
    let tall = [open("providers.program"), open("providers.mode")];
    window.close();
    drop(home);
    assert_eq!(short, [(true, true), (true, true)]);
    assert_eq!(tall, [(true, false), (true, true)]);
}

#[test]
fn adding_an_account_uses_the_terminal_text_size_for_the_sign_in_grid() {
    use olo_armada_proto::account_login::{HEADER, KEY_BYTES, Kind};
    use olo_rex_term::settings::TEXT_SIZES;
    use std::{
        io::{BufRead, BufReader},
        time::Duration,
    };

    let _lint = olo_kit::lint::Lint::new();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let grid = |size| {
        let (window, dir) = account_pool_window("sign-in-grid", Arc::new(std::sync::Mutex::new(json!({}))), 1060.);
        drawn_sized(&window, 1060., 680., |nodes| nodes.iter().any(account_row));
        let sock_path = dir.join("login");
        let wait = Duration::from_secs(10);
        let peer = rt.block_on(async {
            let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
            ask(&window, move |app, cx| {
                app.config.terminal.font_size = size;
                let user = app.conn.as_ref().unwrap().user().clone();
                let conn = Arc::new(ArmadaConn::LocalUnix { sock_path, user, next_id: Default::default(), wait });
                app.connected_host = Some(serde_json::from_value(json!({"id":"here","label":"Here","address":"local"})).unwrap());
                app.account_ticket(&conn, "private-test");
                app.conn = Some(conn);
                assert!(app.account_command(CliKind::Antigravity, "providers.add", cx));
            });
            let (peer, _) = tokio::time::timeout(wait, listener.accept()).await.unwrap().unwrap();
            peer.into_std().unwrap()
        });
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(wait)).unwrap();
        let mut from = BufReader::new(peer);
        let mut header = String::new();
        from.read_line(&mut header).unwrap();
        assert!(header.starts_with(HEADER));
        assert_eq!(Kind::read(&mut from).unwrap().0, Kind::Start);
        Kind::Key.send(from.get_mut(), &[7; KEY_BYTES]).unwrap();
        let (kind, bytes) = Kind::read(&mut from).expect("the sign-in terminal tells the host its size");
        assert_eq!(kind, Kind::Size);
        window.close();
        (u16::from_be_bytes([bytes[0], bytes[1]]), u16::from_be_bytes([bytes[2], bytes[3]]))
    };
    let small = grid(TEXT_SIZES.0);
    let large = grid(TEXT_SIZES.1);
    assert!(small.0 > large.0 && small.1 > large.1, "the host got {small:?} and {large:?} for the smallest and largest text");
}

#[test]
fn a_blocked_account_page_says_its_own_fault_with_the_failed_change_under_it() {
    if !crate::projects::test_host::alone_in("en", "account_tests::a_blocked_account_page_says_its_own_fault_with_the_failed_change_under_it") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let failure = json!({"at":FAILED_AT,"target":"account_pool","cause":older()});
    let row = Arc::new(std::sync::Mutex::new(json!({"phase":"blocked","reason":"save_failed","fault":true,"actions":["retry"],"mode_failure":failure})));
    let (window, _home) = account_pool_window("mode-blocked", row.clone(), 1060.);
    let said = older_antigravity();
    let said = said.strip_prefix("Antigravity · ").unwrap().to_owned();
    assert!(comes_to_show(&window, "Antigravity accounts"));
    // (Every check is made before any is judged, so one run says all that is wrong.)
    let mut wrong = Vec::new();
    let mut check = |held: bool, what: &str| {
        if !held {
            wrong.push(what.to_owned());
        }
    };
    let top = |words: &str| olo_kit::lint::nodes(&window).into_iter().filter(|n| n.name.as_deref() == Some(words)).map(|n| n.y).collect::<Vec<_>>();
    check(top(SAVE_AGAIN).len() == 1, "blocked: the heading doesn't say what mends the fault");
    check(top(&said).len() == 1, "blocked: the failed change isn't said once");
    check(top(SAVE_AGAIN).first() < top(&said).first(), "blocked: the failed change isn't under the fault");
    let faults = ask(&window, |app, _| app.provider_faults());
    check(faults.len() == 1 && faults[0].said == format!("Antigravity · {SAVE_AGAIN}"), "blocked: the tab's fault isn't the row's own");
    let details = ask(&window, |app, _| crate::account_dialog::details(app.account_program(CliKind::Antigravity).unwrap(), None));
    assert!(comes_to_show(&details, "Close"), "Details never opened");
    check(shows(&details, SAVE_AGAIN), "blocked: Details doesn't say what mends the fault");
    check(!olo_kit::lint::nodes(&details).iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains(UNCHANGED))), "blocked: Details repeats the failed change");
    details.close();

    // Retry can't save it any more. Only a new sign-in helps.
    *row.lock().unwrap() = json!({
        "phase":"blocked","reason":"save_failed","fault":true,"actions":["retry","add"],"mode_failure":failure,
        "accounts":[{"id":"a1","label":"zoe@example.test","active":true,"disabled":false,"sign_in":1,"revision":1,
            "eligibility":"rejected","reading":"current","windows":[]}]
    });
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::ProvidersUpdated(app.providers.clone()))), cx));
    let asks = comes_to_show(&window, "Sign in to the active account again to let the change finish.");
    check(asks && top(SAVE_AGAIN).is_empty(), "blocked for good: the page sends the person to a save that can't succeed");

    // Retry mended the fault. The page is a healthy one, and the failed change stays
    // under its heading until the host drops it.
    *row.lock().unwrap() = json!({"mode_failure":failure});
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::ProvidersUpdated(app.providers.clone()))), cx));
    let mended = std::time::Instant::now() + crate::projects::test_host::WAIT;
    while ask(&window, |app, _| app.account_program(CliKind::Antigravity).is_none_or(|p| p.fault)) {
        assert!(std::time::Instant::now() < mended, "the host's mended row never came");
    }
    olo_kit::lint::settle(&window);
    check(top("1 account").len() == 1, "mended: the heading doesn't count the accounts");
    check(top(SAVE_AGAIN).is_empty(), "mended: the fault is still said");
    check(top(&said).len() == 1, "mended: the failed change isn't said once");
    check(top("Antigravity accounts").first() < top(&said).first(), "mended: the failed change isn't under the heading");
    check(ask(&window, |app, _| app.provider_faults().len()) == 1, "mended: the failed change isn't counted");
    window.close();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_account_page_offers_add_account_once_at_every_width() {
    if !crate::projects::test_host::alone_in("en", "account_tests::the_account_page_offers_add_account_once_at_every_width") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let (window, _home) = account_pool_window("add-once", Arc::new(std::sync::Mutex::new(json!({}))), 1060.);
    assert!(comes_to_show(&window, "1 account"));
    // The button sits beside the mode field where both fit and in the footer where they
    // don't: narrower and wider than the 430 points at which the heading changes form.
    let mut wrong = Vec::new();
    for width in (340..=700).step_by(30).map(|w| w as f32) {
        let (nodes, _) = drawn_sized(&window, width, 680., |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Details…")));
        let offered = nodes.iter().filter(|n| n.name.as_deref() == Some("Add Account…")).count();
        if offered != 1 {
            wrong.push((width, offered));
        }
    }
    window.close();
    assert!(wrong.is_empty(), "Add Account… offered other than once at (width, times): {wrong:?}");
}

#[test]
fn the_least_window_keeps_the_account_list_whole_beside_a_failed_change() {
    use olo_kit_base::commands::UiNode;
    if !crate::projects::test_host::alone_in("en", "account_tests::the_least_window_keeps_the_account_list_whole_beside_a_failed_change") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let failure = json!({"at":FAILED_AT,"target":"account_pool","cause":older()});
    let row = Arc::new(std::sync::Mutex::new(json!({"mode_failure":failure})));
    let (window, _home) = account_pool_window("mode-least", row.clone(), 1060.);
    let cause = "Account Pool needs Antigravity 1.5.30 or later. This host has 1.5.21.";
    let said = format!("{UNCHANGED} {cause} {}", crate::provider_accounts::time(FAILED_AT));
    assert!(comes_to_show(&window, "1 account"));
    // (Every check is made before any is judged, so one run says all that is wrong.)
    let mut wrong = Vec::new();
    let mut check = |held: bool, what: &str, nodes: &[UiNode]| {
        if !held {
            let seen: Vec<String> =
                nodes.iter().filter(|n| !n.offscreen && n.name.is_some() && n.y > 60.).map(|n| format!("{} {:?} y {} h {}", n.role, n.name.as_deref().unwrap(), n.y, n.height)).collect();
            wrong.push(format!("{what}: {seen:#?}"));
        }
    };
    let named = |nodes: &[UiNode], words: &str| nodes.iter().filter(|n| !n.offscreen && n.name.as_deref() == Some(words)).cloned().collect::<Vec<_>>();
    // The list's one row, whole: under the page's words and over its footer's buttons.
    let whole = |nodes: &[UiNode]| {
        let Some(account) = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("zoe@example.test"))) else { return false };
        let (top, bottom) = (account.y, account.y + account.height);
        let over = ["Mode unchanged", "Couldn’t save sign-in", cause, SAVE_AGAIN, said.as_str()];
        let under = ["Details…", "Refresh", "Retry", "Change Account…"];
        !account.offscreen
            && account.height >= m::LIST_ROW - 0.5
            && bottom <= MIN_HEIGHT
            && over.iter().flat_map(|words| named(nodes, words)).all(|n| n.y + n.height <= top + 0.5)
            && under.iter().flat_map(|words| named(nodes, words)).all(|n| n.y >= bottom - 0.5)
    };
    let least = |window: &olo_kit::WindowHandle<ArmadaApp>| drawn_sized(window, MIN_WIDTH, MIN_HEIGHT, |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Refresh"))).0;

    // Tall, the failed change is a wrapped line of its own under the heading.
    let nodes = olo_kit::lint::nodes(&window);
    check(named(&nodes, &said).len() == 1 && named(&nodes, cause).is_empty(), "tall: the failed change isn't one line under the heading", &nodes);

    // At the least size the heading's row says it, and the list keeps its room.
    let nodes = least(&window);
    check(whole(&nodes), "least, alone: the account's row isn't whole between the heading and the footer", &nodes);
    let (word, why) = (named(&nodes, "Mode unchanged"), named(&nodes, cause));
    check(why.len() == 1 && word.iter().any(|w| (w.y - why[0].y).abs() < m::LABEL_ROW && w.x < why[0].x), "least, alone: the heading doesn't read “Mode unchanged” with the cause after it", &nodes);
    check(named(&nodes, &said).is_empty(), "least, alone: the wrapped line is still drawn", &nodes);

    // A fault of the page's own keeps the heading, and the failed change waits for room.
    *row.lock().unwrap() = json!({"phase":"blocked","reason":"save_failed","fault":true,"actions":["retry"],"mode_failure":failure});
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::ProvidersUpdated(app.providers.clone()))), cx));
    let blocked = std::time::Instant::now() + crate::projects::test_host::WAIT;
    while ask(&window, |app, _| app.account_program(CliKind::Antigravity).is_none_or(|p| !p.fault)) {
        assert!(std::time::Instant::now() < blocked, "the host's blocked row never came");
    }
    let nodes = least(&window);
    check(whole(&nodes), "least, blocked: the account's row isn't whole between the heading and the footer", &nodes);
    check(!named(&nodes, "Couldn’t save sign-in").is_empty() && named(&nodes, SAVE_AGAIN).len() == 1, "least, blocked: the heading isn't the fault's word and reason", &nodes);
    check(named(&nodes, "Mode unchanged").is_empty() && named(&nodes, cause).is_empty() && named(&nodes, &said).is_empty(), "least, blocked: the failed change is drawn", &nodes);

    // A pool with no account yet has a hint of its own, which is no fault: the failed
    // change takes its place in the heading.
    *row.lock().unwrap() = json!({"phase":"blocked","reason":"no_account","accounts":[],"mode_failure":failure});
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::ProvidersUpdated(app.providers.clone()))), cx));
    let emptied = std::time::Instant::now() + crate::projects::test_host::WAIT;
    while ask(&window, |app, _| app.account_program(CliKind::Antigravity).is_none_or(|p| !p.accounts.is_empty())) {
        assert!(std::time::Instant::now() < emptied, "the host's empty row never came");
    }
    let nodes = least(&window);
    let (word, why) = (named(&nodes, "Mode unchanged"), named(&nodes, cause));
    check(
        why.len() == 1 && word.iter().any(|w| (w.y - why[0].y).abs() < m::LABEL_ROW && w.x < why[0].x) && named(&nodes, "Add an account to sign in on this host.").is_empty(),
        "least, no account: the heading doesn't read “Mode unchanged” with the cause in the hint's place",
        &nodes,
    );
    window.close();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Armada's window 346 points wide on a host that says how its programs stand (the
/// table's rows are taller there), Antigravity in Account Pool with its one account
/// chosen, so the page has its summary line. The row its stand-in host gives is `row`'s.
fn chosen_account_window(name: &str) -> (olo_kit::WindowHandle<ArmadaApp>, Arc<std::sync::Mutex<serde_json::Value>>, crate::test_dir::TestDir) {
    let row = Arc::new(std::sync::Mutex::new(json!({})));
    let (window, home) = account_pool_window(name, row.clone(), MIN_WIDTH);
    ask(&window, |app, cx| {
        app.providers[0].program = Some(
            serde_json::from_value(json!({
                "target":{"host":"local","user":"ana","cli":"antigravity","recipe":1,"revision":1,"installed":"1.6.1"},
                "detected":null,"custom":false,"checked":true,"owned":false,"version":"1.6.1","issue":null,"operation":null
            }))
            .unwrap(),
        );
        cx.invalidate();
    });
    drawn_sized(&window, MIN_WIDTH, 680., |nodes| nodes.iter().any(account_row));
    ask(&window, |app, cx| app.pick_account(CliKind::Antigravity, 0, cx));
    (window, row, home)
}

/// The account's row in the list of accounts. (A wide window's table of programs names the
/// account too, in a row that begins with the program.)
fn account_row(n: &olo_kit_base::commands::UiNode) -> bool {
    n.role == "Row" && n.name.as_deref().is_some_and(|name| name.starts_with("zoe@example.test"))
}

#[test]
fn a_failed_program_keeps_its_reason_and_the_selected_account_on_providers() {
    use olo_kit::lint;

    let _lint = lint::Lint::new();
    let (window, _, _home) = chosen_account_window("failed-program");
    let reason = "No space left on device";
    ask(&window, move |app, cx| {
        let program = &mut app.providers[0];
        program.cli_available = false;
        program.program = Some(
            serde_json::from_value(json!({
                "target":{"host":"local","user":"ana","cli":"antigravity","recipe":1,"revision":1},
                "custom":false,"checked":true,"owned":false,
                "operation":{"id":"sample","step":"failed","issue":format!("{}\n{reason}", "The installer stopped. ".repeat(20))}
            }))
            .unwrap(),
        );
        cx.invalidate();
    });
    for (width, height) in [(406., 752.), (530., 357.), (MIN_WIDTH, MIN_HEIGHT)] {
        let (nodes, _) = drawn_sized(&window, width, height, |nodes| nodes.iter().any(account_row));
        let account = nodes.iter().find(|n| account_row(n)).unwrap();
        let error = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref().is_some_and(|s| s.ends_with(reason))).expect("the selected program's error");
        assert!(!error.offscreen && !error.clickable && error.y + error.height <= account.y);
        assert!(!account.offscreen && account.selected == Some(true) && account.height >= m::LIST_ROW - 0.5 && account.y + account.height < height);
        assert!(lint::drawn(&window, olo_kit::review::drawn_text).iter().any(|t| t.label.ends_with(reason)));
        assert!(ask(&window, |app, cx| app.menus(cx).iter().flat_map(|menu| menu.entries(APP_ID).entries).any(|item| item.command == "providers.install" && item.enabled)));
    }
    window.close();
}

#[test]
fn provider_dividers_keep_the_last_columns_and_the_account_row_in_view() {
    use olo_kit::{MouseButton, point, px};
    use olo_kit_base::commands::UiNode;
    use std::time::Duration;
    if !crate::projects::test_host::alone_in("en", "account_tests::provider_dividers_keep_the_last_columns_and_the_account_row_in_view") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let (window, _, _home) = chosen_account_window("provider-dividers");
    let wide = || drawn_sized(&window, 720., 680., |_| true).0;
    let headers = |nodes: &[UiNode], name: &str| nodes.iter().filter(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some(name)).max_by(|a, b| a.y.total_cmp(&b.y)).cloned().unwrap();
    let mut missing = Vec::new();
    for name in ["Program", "Account"] {
        let nodes = wide();
        let first = headers(&nodes, name);
        let from = point(px(first.x + first.width), px(first.y + first.height / 2.));
        let to = point(px(705.), from.y);
        let wait = Duration::from_secs(5);
        ask(&window, move |_, cx| cx.headless_move(from, None, Default::default())).recv_timeout(wait).unwrap();
        ask(&window, move |_, cx| cx.headless_button(from, MouseButton::Left, true)).recv_timeout(wait).unwrap();
        ask(&window, move |_, cx| cx.headless_move(to, Some(MouseButton::Left), Default::default())).recv_timeout(wait).unwrap();
        ask(&window, move |_, cx| cx.headless_button(to, MouseButton::Left, false)).recv_timeout(wait).unwrap();
        let after = wide();
        assert!(headers(&after, name).width > first.width, "{name} did not resize");
        for title in nodes.iter().filter(|n| n.role == "ColumnHeader" && (n.y - first.y).abs() < 1. && n.x > first.x) {
            if !after.iter().any(|n| n.role == title.role && n.name == title.name && (n.y - first.y).abs() < 1. && n.width >= 32. && !n.offscreen) {
                missing.push(title.name.clone());
            }
        }
    }
    let narrow = drawn_high(&window, 680.);
    let short = drawn_high(&window, MIN_HEIGHT);
    window.close();
    assert!(missing.is_empty(), "columns lost after resizing: {missing:?}");
    assert!(headers(&narrow, "Status").width >= 72.);
    assert!(narrow.iter().filter(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Action")).all(|n| n.width >= 72.));
    assert!(short.iter().any(|n| account_row(n) && !n.offscreen && n.height >= m::LIST_ROW - 0.5));
}

#[test]
fn provider_dividers_keep_the_full_failure_status_in_a_narrow_window() {
    use olo_kit::words::tr;
    let languages = olo_kit::words::LANGUAGES.each_ref().map(|language| language.code);
    if crate::projects::test_host::alone_in_each(&languages, "account_tests::provider_dividers_keep_the_full_failure_status_in_a_narrow_window").is_none() {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let (window, row, _home) = chosen_account_window("provider-status");
    with_failed_change(&window, &row, true);
    let mut cut = Vec::new();
    for (words, state) in [
        ("Mode unchanged", None),
        ("Couldn’t verify accounts", Some(json!({"phase":"blocked","fault":true}))),
        ("Mode change stopped", Some(json!({"phase":"switching","reason":"mode_change","fault":true}))),
        ("Account change stopped", Some(json!({"phase":"starting","fault":true}))),
    ] {
        if let Some(state) = state {
            *row.lock().unwrap() = state;
            ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::ProvidersUpdated(app.providers.clone()))), cx));
        }
        let words = tr(words);
        let (nodes, _) = drawn_sized(&window, MIN_WIDTH, 680., |nodes| nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|text| text.contains(words))));
        let header = nodes.iter().filter(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some(tr("Status"))).min_by(|a, b| a.y.total_cmp(&b.y)).unwrap();
        let measured = ask(&window, move |_, _| f32::from(style::text_width(words, style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL))));
        if header.width < measured + m::CELL_INSET + 16. {
            cut.push((words, measured, header.width));
        }
    }
    window.close();
    assert!(cut.is_empty(), "status after its dot and insets: {cut:?}");
}

/// What `nodes` show named `words`.
fn named_in(nodes: &[olo_kit_base::commands::UiNode], words: &str) -> Vec<olo_kit_base::commands::UiNode> {
    nodes.iter().filter(|n| !n.offscreen && n.name.as_deref() == Some(words)).cloned().collect()
}

/// `window` drawn 346 points wide and `h` high.
fn drawn_high(window: &olo_kit::WindowHandle<ArmadaApp>, h: f32) -> Vec<olo_kit_base::commands::UiNode> {
    let sized = |nodes: &[olo_kit_base::commands::UiNode]| nodes.iter().any(|n| n.role == "Window" && (n.height - h).abs() < 0.5) && nodes.iter().any(|n| n.name.as_deref() == Some("Refresh"));
    drawn_sized(window, MIN_WIDTH, h, sized).0
}

/// The stand-in host's row with a failed mode change or without, once the app has it.
fn with_failed_change(window: &olo_kit::WindowHandle<ArmadaApp>, row: &std::sync::Mutex<serde_json::Value>, failed: bool) {
    let failure = json!({"at":FAILED_AT,"target":"account_pool","cause":older()});
    *row.lock().unwrap() = if failed { json!({"mode_failure":failure}) } else { json!({}) };
    ask(window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::ProvidersUpdated(app.providers.clone()))), cx));
    let came = std::time::Instant::now() + crate::projects::test_host::WAIT;
    while ask(window, move |app, _| app.account_program(CliKind::Antigravity).is_none_or(|p| p.mode_failure.is_some() != failed)) {
        assert!(std::time::Instant::now() < came, "the host's row never came");
    }
}

/// [`chosen_account_window`]'s window at every height of `band`: the first that draws the
/// page tall, and what was wrong at any. The page is one form or the other, the account's
/// row is whole between what is said over the list and what is under it, and the footer
/// is drawn inside the window.
fn walk_heights(window: &olo_kit::WindowHandle<ArmadaApp>, failed: bool, band: std::ops::RangeInclusive<u16>) -> (Option<f32>, Vec<String>) {
    let said = format!("{UNCHANGED} Account Pool needs Antigravity 1.5.30 or later. This host has 1.5.21. {}", crate::provider_accounts::time(FAILED_AT));
    let (mut switch, mut seen) = (None, Vec::new());
    let first = f32::from(*band.start());
    for h in band {
        let h = f32::from(h);
        let nodes = drawn_high(window, h);
        let tall = !named_in(&nodes, "Agent Programs").is_empty();
        let mut miss = |held: bool, what: &str| {
            if !held {
                seen.push(format!("{h}: {what}"));
            }
        };
        miss(tall || switch.is_none(), "short again above a tall height");
        if tall && switch.is_none() {
            switch = Some(h);
            let drawn = nodes.iter().filter(|n| !n.offscreen && n.y > 60.);
            let drawn: Vec<String> = drawn.map(|n| format!("{} {:?} x {} y {} w {} h {}", n.role, n.name.as_deref().unwrap_or(""), n.x, n.y, n.width, n.height)).collect();
            eprintln!("first tall at {h}, failed change {failed}: {drawn:#?}");
        }
        // One form or the other, never the table over the short heading.
        miss(tall != named_in(&nodes, "Antigravity accounts").is_empty(), "the table and the heading are of different forms");
        miss(tall != nodes.iter().any(|n| !n.offscreen && n.role == "ComboBox" && n.name.as_deref() == Some("Program:")), "the table and the Program menu are both drawn, or neither");
        let details = named_in(&nodes, "Details…");
        miss(!details.is_empty(), "Details… isn't drawn");
        let Some(at) = nodes.iter().find(|n| account_row(n) && !n.offscreen) else {
            miss(false, "the account's row isn't drawn");
            continue;
        };
        let (top, bottom) = (at.y, at.y + at.height);
        let field = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some("Antigravity signs in with:")).map_or(0., |n| n.y + n.height);
        let over = ["Antigravity accounts", "Ready", "Mode unchanged", "1 account", "Account", said.as_str()];
        let under = ["Current", "Details…", "Refresh", "Change Account…"];
        miss(at.height >= m::LIST_ROW - 0.5, "the account's row isn't whole");
        miss(top >= field && over.iter().flat_map(|words| named_in(&nodes, words)).all(|n| n.y + n.height <= top + 0.5), "the account's row is under what is said over the list");
        miss(
            under.iter().flat_map(|words| named_in(&nodes, words)).all(|n| n.y >= bottom - 0.5 && n.y + n.height <= h),
            "the account's row runs into the summary or the footer, or the footer out of the window",
        );
        miss(nodes.iter().filter(|n| n.role == "Row" && !account_row(n) && !n.offscreen).all(|n| n.y + n.height <= field), "the programs' table runs into the page under it");
        if tall {
            miss(named_in(&nodes, "Current").len() == 1, "the tall page has no summary line");
            miss(named_in(&nodes, &said).len() == usize::from(failed), "the tall page's wrapped line");
        }
        // The page turns tall as soon as its list holds one row: at the first tall height
        // the footer is under the row by the list's edge, the summary and their two gaps,
        // and under two points more.
        if switch == Some(h) {
            miss(details.iter().all(|n| n.y - bottom < 2. * m::SPACING + m::CONTROL_HEIGHT + 3.), "the first tall height has more room than one row needs");
        }
    }
    // (The band must hold both forms.)
    match switch {
        None => seen.push(format!("no height in the band was tall (failed change {failed})")),
        Some(h) if h <= first => seen.push(format!("no height in the band was short (failed change {failed})")),
        _ => {}
    }
    (switch, seen)
}

#[test]
fn the_account_page_is_tall_only_where_its_list_keeps_a_whole_row() {
    if !crate::projects::test_host::alone_in("en", "account_tests::the_account_page_is_tall_only_where_its_list_keeps_a_whole_row") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let (window, row, _home) = chosen_account_window("mode-switch");
    let mut wrong = Vec::new();
    let mut switches = Vec::new();
    for failed in [false, true] {
        with_failed_change(&window, &row, failed);
        // (Every height from under the least tall page to over the tallest one a failed
        // change makes: the window is 118 points taller than its page here.)
        let (switch, seen) = walk_heights(&window, failed, 430..=540);
        switches.push(switch);
        if !seen.is_empty() {
            wrong.push(format!("failed change {failed}, first tall at {switch:?}:\n  {}", seen.join("\n  ")));
        }
    }
    // The section's quota line comes under the table only where the page has its height
    // too: with the failed change still said, the list keeps its row at every height.
    ask(&window, |app, cx| {
        let mut agy = serde_json::to_value(&app.providers[0]).unwrap();
        agy["quota_issue"] = json!({"reason":"output","version":[1,5,31]});
        app.providers[0] = serde_json::from_value(agy).unwrap();
        cx.invalidate();
    });
    let (mut came, mut seen) = (None, Vec::new());
    for h in 520..=570_u16 {
        let h = f32::from(h);
        let nodes = drawn_high(&window, h);
        let quota = nodes.iter().find(|n| !n.offscreen && n.role == "Label" && n.name.as_deref().is_some_and(|said| said.contains("Antigravity 1.5.31")));
        let field = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some("Antigravity signs in with:")).map_or(0., |n| n.y);
        if let Some(line) = quota {
            came.get_or_insert(h);
            if line.y + line.height > field + 0.5 {
                seen.push(format!("{h}: the quota line runs into the mode field"));
            }
        }
        let whole = nodes.iter().find(|n| account_row(n) && !n.offscreen).filter(|at| at.height >= m::LIST_ROW - 0.5);
        let details = named_in(&nodes, "Details…");
        match whole {
            Some(at) if !details.is_empty() && details.iter().all(|n| n.y >= at.y + at.height - 0.5 && n.y + n.height <= h) => {}
            _ => seen.push(format!("{h}: the account's row isn't whole over a drawn footer (quota line drawn: {})", quota.is_some())),
        }
    }
    if came.is_none() {
        seen.push("the quota line came at no height from 520 to 570".into());
    }
    if !seen.is_empty() {
        wrong.push(format!("with a quota line, first drawn at {came:?}:\n  {}", seen.join("\n  ")));
    }
    window.close();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A failed change takes room, so the page turns tall later with one.
    assert!(switches[0] < switches[1], "first tall heights without and with a failed change: {switches:?}");
}

#[test]
fn a_window_with_a_title_bar_of_its_own_gives_its_page_the_height_under_it() {
    if !crate::projects::test_host::alone_in("en", "account_tests::a_window_with_a_title_bar_of_its_own_gives_its_page_the_height_under_it") {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let (window, row, _home) = chosen_account_window("mode-title-bar");
    let mut wrong = Vec::new();
    for failed in [false, true] {
        with_failed_change(&window, &row, failed);
        ask(&window, |app, cx| {
            app.standalone_csd = false;
            cx.invalidate();
        });
        let (plain, seen) = walk_heights(&window, failed, 440..=530);
        if !seen.is_empty() {
            wrong.push(format!("no title bar, failed change {failed}, first tall at {plain:?}:\n  {}", seen.join("\n  ")));
        }
        // The window draws its own title bar, as it does on a desktop that draws none.
        ask(&window, |app, cx| {
            app.standalone_csd = true;
            cx.invalidate();
        });
        let (barred, seen) = walk_heights(&window, failed, 470..=560);
        if !seen.is_empty() {
            wrong.push(format!("title bar, failed change {failed}, first tall at {barred:?}:\n  {}", seen.join("\n  ")));
        }
        if plain.map(|h| h + crate::CSD_BAR_HEIGHT) != barred {
            wrong.push(format!("failed change {failed}: first tall at {plain:?} with no title bar and at {barred:?} with one, {} points high", crate::CSD_BAR_HEIGHT));
        }
    }
    window.close();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Whatever stopped a change of the sign-in mode, Providers told the person to close other
/// clients. A stopped change of the account had its Retry and no word. An agent without a
/// message kept the account from being changed, and nothing said which agent it was.
#[test]
fn a_change_that_cannot_go_on_says_why() {
    let Some(language) = crate::projects::test_host::alone_in_each(&["en", "de"], "account_tests::a_change_that_cannot_go_on_says_why") else {
        return;
    };
    let _lint = olo_kit::lint::Lint::new();
    if language == "de" {
        return the_longest_cause_is_whole_in_every_tile();
    }
    let row = Arc::new(std::sync::Mutex::new(json!({
        "mode":null,"phase":"switching","reason":"mode_change","fault":true,"actions":["retry"],"accounts":[],"change_id":"first",
        "mode_failure":{"at":FAILED_AT,"target":"direct","cause":{"reason":"token_manager"}}
    })));
    let (window, _home) = account_pool_window("stopped-change", row.clone(), 1060.);
    let said = format!("{UNCHANGED} Token Manager isn’t ready on this host. {}", crate::provider_accounts::time(FAILED_AT));
    let mode =
        comes_to_show(&window, &said) && shows(&window, "Retry") && !shows(&window, "Close other clients to let the change finish.") && row_of(&window, "Antigravity").contains("Mode change stopped");

    let stuck = "“lead” ended twice before its fresh session began. See its terminal, then choose Retry.";
    *row.lock().unwrap() = json!({"phase":"starting","fault":true,"actions":["retry"],"change_id":"second","stuck":stuck});
    ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::ProvidersUpdated(app.providers.clone()))), cx));
    let account = comes_to_show(&window, &format!("Account change stopped · {stuck}")) && shows(&window, "Retry") && row_of(&window, "Antigravity").contains("Account change stopped");

    let card = ask(&window, |app, cx| {
        let preview = serde_json::from_value(json!({
            "revision":REVISION,"cli":"antigravity","action":"change","operation":"third","generation":2,"missing":0,
            "affected":[{"tree":"studio","handle":"pat","running":true,"jobs":[],"conflicts":["unconfirmed"]}]
        }))
        .unwrap();
        crate::account_dialog::review(preview, None, None, app.connect_generation, cx.messenger()).unwrap()
    });
    let listed = drawn_until(&card, |nodes| {
        let has = |words: &[&str]| nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| words.iter().all(|part| name.contains(part))));
        (has(&["Resolve the listed conflicts before changing the account."]) && has(&["pat", "Send it a message or stop it first"])).then(|| !has(&["Change Account"]))
    }) == Some(true);
    card.close();
    window.close();
    assert_eq!([mode, account, listed], [true; 3], "what the page says of a sign-in mode, of an account, and the preview");
}

/// A cause ends with what to do next, which a line cut short loses. This is the longest one,
/// in German. The accounts keep a row under it, and the footer stays in the window.
fn the_longest_cause_is_whole_in_every_tile() {
    use olo_kit::words::tr;
    let cause = "The active account’s sign-in on this host is incomplete, or it isn’t the one Token Manager saved last. Nothing was overwritten. Sign in to that account again in Providers.";
    let said = olo_kit::words::of_said(cause);
    assert_ne!(said, cause, "the cause isn't in German");
    let row = Arc::new(std::sync::Mutex::new(json!({"phase":"starting","fault":true,"actions":["retry"],"change_id":"third","stuck":cause})));
    let (window, _home) = account_pool_window("stopped-tiles", row, 1060.);
    let mut wrong = Vec::new();
    // As the window opens, then zoomed and in each tile of a screen of 1280 × 800.
    for (width, height) in [(1060., 680.), (1254., 753.), (618., 753.), (1254., 357.), (618., 357.), (407., 753.), (1254., 226.)] {
        let (nodes, _) = drawn_sized(&window, width, height, |nodes| nodes.iter().any(account_row));
        let with = |words: &str| nodes.iter().filter(|n| !n.offscreen && n.name.as_deref().is_some_and(|name| name.contains(words))).cloned().collect::<Vec<_>>();
        let mut miss = |held: bool, what: &str| {
            if !held {
                wrong.push(format!("{width} × {height}: {what}"));
            }
        };
        let lines = with(&said);
        let whole = lines.iter().any(|n| {
            let (name, wide) = (n.name.clone().unwrap(), n.width);
            let (line, high) = ask(&window, move |_, _| {
                let line = f32::from(style::text_width(name.clone(), style::SMALL_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL)));
                (line, crate::providers::said_height(&name, wide + 1.) - m::TIGHT)
            });
            line <= wide + 0.5 || n.height >= high - 1.
        });
        miss(whole, "the cause is cut short");
        miss(!with(tr("Account change stopped")).is_empty(), "nothing says that the change stopped");
        let account = nodes.iter().find(|n| account_row(n)).unwrap();
        let bottom = account.y + account.height;
        miss(!account.offscreen && account.height >= m::LIST_ROW - 0.5 && lines.iter().all(|n| n.y + n.height <= account.y + 0.5), "the account's row isn't whole under the cause");
        let footer = ["Retry", "Refresh"].map(|words| named_in(&nodes, tr(words)).iter().any(|n| n.y >= bottom - 0.5 && n.y + n.height <= height));
        miss(footer == [true; 2], "the footer isn't under the row and in the window");
    }
    window.close();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
