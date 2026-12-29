//! A private supervisor publishes ordinary desktop records in a scratch
//! directory. Nothing here contacts a session or starts an installer.

use super::*;

const DISPLAY: &str = "fixture";
const CHOICE: &str = "upgrade-choice-fixture";
const SOURCE: &str = "upgrade-fixture.source.json";
const OFFER: &str = "upgrade-fixture.json";
const HEARD: &str = "upgrade-releases-fixture.json";

fn publish(dir: &Path, name: &str, value: Value) {
    updates::write_atomic(&dir.join(name), &serde_json::to_vec(&value).unwrap()).unwrap();
}

fn source(dir: &Path, selected: Source) -> SourceState {
    let source =
        SourceState { generation: "one".into(), installation: "fixture".into(), version: Some("2026.12.11".into()), repositories: true, folders: true, selected: Some(selected), ..Default::default() };
    publish(dir, SOURCE, json!(source));
    source
}

fn release(source: &SourceState) -> Value {
    json!({
        "generation":source.generation, "selected":source.selected, "programs":[],
        "release":{"version":"2026.12.14", "tag":"v2026.12.14", "checksum":"a".repeat(64), "summary":"private release notes"}
    })
}

fn status(dir: &Path) -> Status {
    Status::read(dir, DISPLAY).unwrap()
}

#[test]
fn deferred_review_pins_the_source_tag_and_checksum_even_when_the_version_matches() {
    let home = crate::test_dir::new("update-offer-");
    let dir = home.path();
    let from = source(dir, Source::official());
    let first = release(&from);
    publish(dir, OFFER, first.clone());
    let before = status(dir);
    assert!(before.same_offer(&status(dir)));
    for (key, replacement) in [("tag", "v2026.12.14.2".to_owned()), ("checksum", "b".repeat(64))] {
        let mut changed = first.clone();
        changed["release"][key] = replacement.into();
        publish(dir, OFFER, changed);
        let current = status(dir);
        assert!(current.available && current.offered == before.offered);
        assert!(!before.same_offer(&current));
    }
    let mut missing = first.clone();
    missing["release"]["checksum"] = Value::Null;
    publish(dir, OFFER, missing);
    assert!(!status(dir).same_offer(&status(dir)));
    let mut other = first;
    other["release"]["repo"] = "other/desktop".into();
    publish(dir, OFFER, other);
    assert!(!status(dir).available);
    assert!(!dir.join(CHOICE).exists());
}

#[test]
fn update_status_keeps_desktop_sources_separate_from_rex_channels() {
    let home = crate::test_dir::new("update-source-");
    let dir = home.path();
    let from = source(dir, Source::official());
    let mut offer = release(&from);
    publish(dir, OFFER, offer.clone());
    let report = status(dir).report();
    assert_eq!(report["scope"], "desktop");
    assert_eq!(report["source"], "official");
    assert_eq!(report["channel"], "stable");
    assert_eq!(report["automation"], "notify");
    assert_eq!(report["approval_required"], true);
    assert_eq!(report["channel_editable"], false);
    assert_eq!(report["automation_editable"], false);
    assert!(!report.to_string().contains("private"));
    assert!(!report.to_string().contains(&"a".repeat(64)));
    for phase in ["downloading", "unpacking", "installing"] {
        offer["installing"] = json!({"doing":phase,"fraction":0.25});
        publish(dir, OFFER, offer.clone());
        let report = status(dir).report();
        assert_eq!(report["phase"], phase);
        assert_eq!(report["progress"], 0.25);
        assert_eq!(report["available"], false);
    }
    offer["installing"] = json!({"doing":"private server text","fraction":2});
    publish(dir, OFFER, offer);
    let report = status(dir).report();
    assert_eq!(report["phase"], "installing");
    assert!(report["progress"].is_null());
    assert!(!report.to_string().contains("private"));
    source(dir, Source::Repository("private/fork".into()));
    let report = status(dir).report();
    assert_eq!(report["source"], "repository");
    assert!(report["channel"].is_null());
    assert!(!report.to_string().contains("private"));
    source(dir, Source::Folder(dir.join("private")));
    let report = status(dir).report();
    assert_eq!(report["source"], "build");
    assert!(report["channel"].is_null() && report["automation"].is_null());
    assert!(!report.to_string().contains("private"));
    assert!(!dir.join(CHOICE).exists());
}

#[test]
fn a_private_check_publishes_only_check_and_preserves_a_pending_choice() {
    let home = crate::test_dir::new("update-check-");
    let dir = home.path();
    let from = source(dir, Source::official());
    let choice = dir.join(CHOICE);
    std::fs::write(&choice, "build").unwrap();
    assert!(request_check(dir, DISPLAY, status(dir), Duration::ZERO, || panic!("signalled over an existing choice")).is_err());
    assert_eq!(std::fs::read_to_string(&choice).unwrap(), "build");
    std::fs::remove_file(&choice).unwrap();
    let checked = request_check(dir, DISPLAY, status(dir), Duration::from_secs(3), || {
        assert_eq!(std::fs::read_to_string(&choice).unwrap(), "check");
        std::fs::remove_file(&choice).unwrap();
        publish(dir, HEARD, json!({"at":100,"newer":true,"version":"2026.12.14"}));
        publish(dir, OFFER, release(&from));
        Ok(())
    })
    .unwrap();
    assert!(checked.available);
    assert_eq!(checked.checked, Some(100));
    assert!(!choice.exists());
    assert!(!std::fs::read_dir(dir).unwrap().flatten().any(|f| f.file_name().as_encoded_bytes().starts_with(b"rex-check-")));
}

#[test]
fn two_fast_checks_can_share_a_timestamp_and_one_wakeup() {
    let home = crate::test_dir::new("update-same-second-");
    let dir = home.path();
    let from = source(dir, Source::official());
    for available in [false, true] {
        let version = if available { "2026.12.14" } else { "2026.12.11" };
        let heard = json!({"at":100,"newer":available,"version":version});
        publish(dir, HEARD, heard.clone());
        if available {
            publish(dir, OFFER, release(&from));
        }
        let checked = request_check(dir, DISPLAY, status(dir), Duration::from_secs(2), || {
            assert_eq!(std::fs::read(dir.join(CHOICE)).unwrap(), b"check");
            std::fs::remove_file(dir.join(CHOICE)).unwrap();
            // Both publications finish before the caller reads the first wakeup.
            let mut asking = heard.clone();
            asking["asking"] = true.into();
            publish(dir, HEARD, asking);
            publish(dir, HEARD, heard);
            Ok(())
        })
        .unwrap();
        assert_eq!(checked.name, if available { "available" } else { "current" });
        assert_eq!(checked.checked, Some(100));
    }
}

#[test]
fn a_source_change_or_silent_supervisor_never_counts_as_a_successful_check() {
    let home = crate::test_dir::new("update-check-late-");
    let dir = home.path();
    let original = source(dir, Source::official());
    let consume = || {
        let choice = dir.join(CHOICE);
        assert_eq!(std::fs::read_to_string(&choice).unwrap(), "check");
        std::fs::remove_file(choice).unwrap();
    };
    let silent = request_check(dir, DISPLAY, status(dir), Duration::ZERO, || {
        consume();
        Ok(())
    });
    assert_eq!(silent.err().as_deref(), Some("Software Update hasn’t reported a result yet."));
    let switched = request_check(dir, DISPLAY, status(dir), Duration::from_secs(3), || {
        consume();
        publish(dir, SOURCE, json!(SourceState { generation: "two".into(), ..original }));
        Ok(())
    });
    assert_eq!(switched.err().as_deref(), Some("The update source changed. Check again."));
    assert!(!dir.join(CHOICE).exists());
}

// Exercise the real command decoder, provider, worker and status files. Each
// window has its own supervisor. It can only record a Preferences request.
pub(super) struct Supervisor {
    dir: PathBuf,
    pub(super) waiting: tokio::sync::Notify,
    pub(super) hidden: tokio::sync::watch::Sender<bool>,
    calls: std::sync::Mutex<Vec<&'static str>>,
    fail: std::sync::atomic::AtomicBool,
}

impl Supervisor {
    fn attach(desk: &client_tests::Desk, dir: &Path) -> Arc<Self> {
        assert!(std::env::var_os("OLO_SESSION_PID").is_none());
        let supervisor = Arc::new(Self { dir: dir.into(), waiting: Default::default(), hidden: tokio::sync::watch::channel(false).0, calls: Default::default(), fail: Default::default() });
        let desktop = Desktop::Private(supervisor.clone());
        olo_kit::lint::drawn(&desk.window, move |cx| cx.update_main_view(|view: &mut RexWindow, _| view.window_requests.review.desktop = desktop).unwrap());
        supervisor
    }

    pub(super) fn read(&self) -> Result<(PathBuf, String, Status), String> {
        let status = Status::read(&self.dir, DISPLAY)?;
        Ok((self.dir.clone(), DISPLAY.into(), status))
    }

    pub(super) fn consume(&self, dir: &Path, display: &str) -> Result<(), String> {
        assert_eq!(dir, self.dir.as_path());
        assert_eq!(display, DISPLAY);
        assert_eq!(std::fs::read(dir.join(CHOICE)).unwrap(), b"check");
        std::fs::remove_file(dir.join(CHOICE)).unwrap();
        self.calls.lock().unwrap().push("check");
        let from = serde_json::from_value(read_json(&dir.join(SOURCE))?).unwrap();
        publish(dir, HEARD, json!({"at":100,"newer":true,"version":"2026.12.14"}));
        publish(dir, OFFER, release(&from));
        Ok(())
    }

    pub(super) fn open(&self, panel: &str) -> Result<(), String> {
        assert_eq!(panel, "about");
        self.calls.lock().unwrap().push("about");
        if self.fail.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Preferences unavailable".into());
        }
        Ok(())
    }
}

fn command(desk: &client_tests::Desk, id: &'static str) -> ProviderRun {
    olo_kit::lint::drawn(&desk.window, move |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.run_command(id, None, cx)).unwrap())
}

async fn outcome(run: ProviderRun) -> Result<Value, String> {
    tokio::time::timeout(Duration::from_secs(5), run.finish()).await.unwrap().map_err(|e| e.message)
}

#[test]
fn local_update_commands_check_and_request_review_without_installing() {
    let Some(desk) = client_tests::Desk::open("ui::updates::desktop_tests::local_update_commands_check_and_request_review_without_installing") else { return };
    let home = crate::test_dir::new("update-commands-");
    let dir = home.path();
    let from = source(dir, Source::official());
    let supervisor = Supervisor::attach(&desk, dir);
    let settings = crate::settings::settings_path();
    assert_eq!(settings, olo_xdg::config_dir().join("rex.json"));
    let saved = std::fs::read(&settings).ok();
    let run = |id| desk.hub.rt.block_on(outcome(command(&desk, id)));

    assert_eq!(run("client.update.status").unwrap()["status"], "unknown");
    for id in ["client.update.accept", "client.update.install"] {
        assert_eq!(run(id).unwrap_err(), "Software Update has no update ready to review.");
    }
    assert!(supervisor.calls.lock().unwrap().is_empty());
    let report = run("client.update.check").unwrap();
    assert_eq!(report["status"], "available");
    assert_eq!(report["available_version"], "2026.12.14");
    assert_eq!(report["checked"], 100);
    assert_eq!(report["approval_required"], true);
    assert_eq!(report["channel_editable"], false);
    assert_eq!(report["automation_editable"], false);
    assert_eq!(run("client.update.status").unwrap(), report);
    assert!(!report.to_string().contains("private"));
    assert!(!report.to_string().contains(&"a".repeat(64)));

    for id in ["client.update.accept", "client.update.install"] {
        let result = run(id).unwrap();
        assert_eq!(result["review_requested"], true);
        assert_eq!(result["install_requested"], false);
    }
    supervisor.fail.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(run("client.update.install").unwrap_err(), "Preferences unavailable");
    let mut waiting = release(&from);
    waiting["waiting"] = true.into();
    publish(dir, OFFER, waiting);
    assert_eq!(run("client.update.check").unwrap()["status"], "waiting");
    assert!(run("client.update.accept").is_err());
    assert_eq!(*supervisor.calls.lock().unwrap(), ["check", "about", "about", "about"]);
    assert!(!dir.join(CHOICE).exists());
    assert_eq!(read_json(&dir.join(SOURCE)).unwrap(), json!(from));
    assert_eq!(std::fs::read(&settings).ok(), saved);
}

#[test]
fn idle_update_command_rechecks_the_offer_when_the_last_window_hides() {
    let Some(desk) = client_tests::Desk::open("ui::updates::desktop_tests::idle_update_command_rechecks_the_offer_when_the_last_window_hides") else { return };
    let home = crate::test_dir::new("update-idle-");
    let dir = home.path();
    let from = source(dir, Source::official());
    let supervisor = Supervisor::attach(&desk, dir);
    let key = BlockKey { host_key: "local".into(), session_id: "test".into(), block_id: "shell".into() };
    const ID: &str = "client.update.accept_when_idle";
    for step in ["cancel", "replace", "ready"] {
        supervisor.hidden.send_replace(false);
        publish(dir, OFFER, release(&from));
        {
            let mut state = desk.hub.state.lock().unwrap();
            let block = crate::hub::BlockRuntime::new(80, 24, &state.active_theme());
            state.blocks.insert(key.clone(), Arc::new(Mutex::new(block)));
        }
        assert!(!busy());
        desk.hub.rt.block_on(async {
            let review = outcome(command(&desk, ID));
            tokio::pin!(review);
            tokio::select! {
                biased;
                result = &mut review => panic!("Review finished while busy: {result:?}"),
                _ = supervisor.waiting.notified() => {}
            }
            assert!(supervisor.calls.lock().unwrap().is_empty());
            assert_eq!(outcome(command(&desk, ID)).await.unwrap_err(), "A review is already waiting.");
            if step == "cancel" {
                outcome(command(&desk, "client.notice.dismiss")).await.unwrap();
                assert_eq!(review.await.unwrap(), cancelled());
                desk.hub.state.lock().unwrap().blocks.remove(&key);
                return;
            }
            if step == "replace" {
                let mut changed = release(&from);
                changed["release"]["checksum"] = "b".repeat(64).into();
                publish(dir, OFFER, changed);
            }
            if step == "ready" {
                let block = desk.hub.state.lock().unwrap().blocks[&key].clone();
                block.lock().unwrap().upload_progress = Some(crate::hub::Transfer { said: "Sending".into(), done: 1, total: 2, key: key.clone(), id: uuid::Uuid::new_v4() });
                assert!(busy());
                supervisor.hidden.send_replace(true);
                tokio::select! {
                    biased;
                    result = &mut review => panic!("Review interrupted the transfer: {result:?}"),
                    _ = tokio::task::yield_now() => {}
                }
                block.lock().unwrap().upload_progress = None;
                desk.window.messenger().send(WinMsg::Redraw);
            } else {
                supervisor.hidden.send_replace(true);
            }
            let result = review.await;
            assert!(desk.hub.state.lock().unwrap().blocks.remove(&key).is_some());
            if step == "replace" {
                assert_eq!(result.unwrap_err(), "Rex or the update changed. Review the update again.");
            } else {
                let result = result.unwrap();
                assert_eq!(result["review_requested"], true);
                assert_eq!(result["install_requested"], false);
            }
        });
    }
    assert_eq!(*supervisor.calls.lock().unwrap(), ["about"]);
    assert!(!dir.join(CHOICE).exists());
}
