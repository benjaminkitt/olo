//! Reopen an Upkeep window against the data owner's latest jobs.
use std::sync::Arc;

use otalk_lang::{Inputs, compile, files::join};
use otalk_runtime::{Host, Node, Runtime};
use serde_json::{Value, json};

struct Owner(Value);

impl Host for Owner {
    fn isolated(&self) -> bool {
        true
    }
    fn kept(&mut self, key: &str, _shape: &str) -> Result<Option<Value>, String> {
        Ok(self.0.get(key).cloned())
    }
}

fn open(owner: Option<&Runtime>, saved: Option<&Runtime>) -> Runtime {
    let files = ["app.otalk", "jobs.otalk"].map(|name| {
        let path = format!("../../data/otalk/apps/upkeep/{name}");
        (name, std::fs::read_to_string(&path).expect(&path))
    });
    let source = join(&files);
    let program = compile(Inputs { app: &source, ..Default::default() }).unwrap();
    let host = Owner(owner.map(Runtime::state).unwrap_or_default());
    let mut vm = Runtime::configured(Arc::new(program), Box::new(host), 1_798_142_400_000, 1, "UTC").unwrap();
    if let Some(old) = saved {
        vm.restore_window(&old.window_state()).unwrap();
    } else {
        vm.open().unwrap();
    }
    vm.render(840., 560.).unwrap();
    vm
}

fn node<'a>(vm: &'a Runtime, key: &str) -> &'a Node {
    vm.last_view().walk().find(|n| n.key == key).unwrap_or_else(|| panic!("Missing {key}"))
}

fn press(vm: &mut Runtime, key: &str) {
    vm.invoke(node(vm, key).callbacks["press"], &[]).unwrap();
    vm.render(840., 560.).unwrap();
}

fn fill(vm: &mut Runtime, field: &str, value: Value) {
    let change = vm.last_view().walk().find(|n| n.label() == field && n.callbacks.contains_key("change")).unwrap().callbacks["change"];
    vm.invoke(change, &[value]).unwrap();
    vm.render(840., 560.).unwrap();
}

#[test]
fn another_jobs_service_does_not_block_saving_a_draft() {
    let mut draft = open(None, None);
    press(&mut draft, "edit");
    fill(&mut draft, "Job", json!("Downstairs filter"));
    let mut other = open(Some(&draft), None);
    press(&mut other, "job-2");
    press(&mut other, "mark");
    let mut resumed = open(Some(&other), Some(&draft));
    assert_eq!(node(&resumed, "edit-last").text(), "2026-11-23");
    press(&mut resumed, "save");
    let mut fresh = open(Some(&resumed), None);
    assert_eq!(node(&fresh, "job-name").text(), "Downstairs filter");
    press(&mut fresh, "job-2");
    assert_eq!(node(&fresh, "last-done").text(), "2026-12-24");
}

#[test]
fn after_a_rename_and_name_reuse_the_old_draft_cannot_overwrite_either_job() {
    let mut draft = open(None, None);
    press(&mut draft, "edit");
    fill(&mut draft, "Interval", json!(6));
    press(&mut draft, "delete");
    let mut other = open(Some(&draft), None);
    press(&mut other, "edit");
    fill(&mut other, "Job", json!("Intake filter"));
    press(&mut other, "save");
    press(&mut other, "new-job");
    fill(&mut other, "Job", json!("Furnace filter"));
    press(&mut other, "save");
    let mut resumed = open(Some(&other), Some(&draft));
    assert!(!resumed.last_view().walk().any(|n| n.key == "delete-job"));
    assert!(!node(&resumed, "stale-job").text().is_empty());
    assert!(resumed.last_view().walk().any(|n| n.kind == "Stepper" && n.text() == "6"));
    for key in ["save", "delete"] {
        assert_eq!(node(&resumed, key).props["disabled"], true);
        assert!(!node(&resumed, key).callbacks.contains_key("press"));
    }
    resumed.key("Ctrl+S", true).unwrap();
    resumed.key("Ctrl+S", false).unwrap();
    assert_eq!(resumed.state()["jobs"], other.state()["jobs"]);
    press(&mut resumed, "cancel");
    press(&mut resumed, "discard/accept");
    assert_eq!(node(&resumed, "job-name").text(), "Intake filter");
}

#[test]
fn an_unfinished_service_stays_with_its_job_and_undo_cannot_erase_a_later_visit() {
    let mut draft = open(None, None);
    press(&mut draft, "job-2");
    fill(&mut draft, "Done on", json!("2026-11-30"));
    let mut other = open(Some(&draft), None);
    press(&mut other, "job-3");
    let mut resumed = open(Some(&other), Some(&draft));
    assert_eq!(node(&resumed, "job-name").text(), "Smoke alarms");
    press(&mut resumed, "mark");
    let mut later = open(Some(&resumed), None);
    press(&mut later, "mark");
    let mut reopened = open(Some(&later), Some(&resumed));
    assert!(!reopened.last_view().walk().any(|n| n.key == "undo"));
    reopened.key("Ctrl+Z", true).unwrap();
    reopened.key("Ctrl+Z", false).unwrap();
    assert_eq!(reopened.state()["jobs"], later.state()["jobs"]);
}

#[test]
fn removing_the_destination_cancels_a_pending_switch_and_keeps_the_draft() {
    let mut draft = open(None, None);
    press(&mut draft, "edit");
    fill(&mut draft, "Job", json!("Upstairs filter"));
    press(&mut draft, "job-2");
    assert!(draft.last_view().walk().any(|n| n.key == "discard"));
    let mut other = open(Some(&draft), None);
    press(&mut other, "job-2");
    press(&mut other, "edit");
    press(&mut other, "delete");
    press(&mut other, "delete-job/accept");
    let mut resumed = open(Some(&other), Some(&draft));
    assert!(!resumed.last_view().walk().any(|n| n.key == "discard"));
    press(&mut resumed, "save");
    let fresh = open(Some(&resumed), None);
    assert_eq!(node(&fresh, "job-name").text(), "Upstairs filter");
}

#[test]
fn closing_ends_undo_but_a_live_window_restore_retains_it() {
    let mut job = open(None, None);
    press(&mut job, "job-2");
    fill(&mut job, "Done on", json!("2024-01-31"));
    press(&mut job, "mark");
    let mut live = open(Some(&job), Some(&job));
    press(&mut live, "undo");
    assert!(!live.last_view().visible_nodes().any(|n| n.key == "last-done"));

    job.event("close", &[]).unwrap();
    let mut reopened = open(Some(&job), Some(&job));
    assert!(!reopened.last_view().visible_nodes().any(|n| n.key == "undo"));
    reopened.key("Ctrl+Z", true).unwrap();
    reopened.key("Ctrl+Z", false).unwrap();
    reopened.render(330., 207.).unwrap();
    assert_eq!(node(&reopened, "current-due").text(), "2024-02-29");
    assert_eq!(reopened.state()["jobs"], job.state()["jobs"]);
}

#[test]
fn closing_keeps_a_proposed_service_date_but_resets_a_recorded_one() {
    let mut job = open(None, None);
    press(&mut job, "job-2");
    fill(&mut job, "Done on", json!("2024-01-31"));
    job.event("close", &[]).unwrap();
    let mut pending = open(Some(&job), Some(&job));
    let day = |vm: &Runtime| vm.last_view().visible_nodes().find(|n| n.label() == "Done on").unwrap().text().to_owned();
    assert_eq!(day(&pending), "2024-01-31");
    press(&mut pending, "mark");
    pending.event("close", &[]).unwrap();
    let reopened = open(Some(&pending), Some(&pending));
    assert_eq!(node(&reopened, "last-done").text(), "2024-01-31");
    assert_eq!(day(&reopened), "2026-12-24");
}
