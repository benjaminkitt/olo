//! Saved checks and the native host act on the same generated children.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Limits, Node, Runtime, View};

fn runtime(app: &str, checks: &str) -> Runtime {
    let program = compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn node<'a>(view: &'a View, key: &str) -> &'a Node {
    view.walk().find(|n| n.key == key).unwrap_or_else(|| panic!("Missing {key} in {view:?}"))
}

const REPORTS: &str = r#"app Reports {
    state decision = "Waiting"
    state copied = 3
    view for line reports.archive {
        Confirmation("Archive these reports?", "Archive", () => decision = "Archived", () => decision = "Kept",
            detail: "They will move out of the inbox.", cancel_label: "Keep", id: "ask")
        Progress("Copying", copied, 8, () => copied = 8, id: "copy")
        Metric("Rate", "16 MB/s", "Since opening the window", id: "speed")
        Form { Property("Status", decision, id: "status") }
    }
}"#;

#[test]
fn generated_controls_keep_their_source_keys_and_callable_actions() {
    let mut vm = runtime(REPORTS, "");
    let view = vm.render(360., 240.).unwrap();
    let decoded: View = serde_json::from_slice(&serde_json::to_vec(&view).unwrap()).unwrap();
    assert_eq!(view, decoded);
    for owner in ["ask", "copy", "speed", "status"] {
        let group = node(&view, owner);
        assert!(group.callbacks.is_empty());
        assert_eq!(group.rules, ["reports.archive"]);
        let prefix = format!("{owner}/");
        for child in view.walk().filter(|n| n.key.starts_with(&prefix)) {
            assert_eq!(child.props["id"], child.key);
            assert_eq!((child.start, child.end, &child.rules), (group.start, group.end, &group.rules));
        }
    }
    let ask = node(&view, "ask");
    assert_eq!(ask.kind, "Confirmation");
    assert_eq!(ask.props["question"], "Archive these reports?");
    assert_eq!(node(&view, "ask/question").props["style"], "heading");
    assert_eq!(node(&view, "ask/detail").text(), "They will move out of the inbox.");
    let actions = node(&view, "ask/actions");
    assert_eq!(actions.kind, "ActionBar");
    assert_eq!(actions.children.iter().map(Node::label).collect::<Vec<_>>(), ["Keep", "Archive"]);
    assert_eq!(actions.children[0].props["kind"], "main");
    assert_eq!(actions.children[1].props["kind"], "plain");
    assert_eq!(node(&view, "copy").kind, "Progress");
    assert_eq!(node(&view, "copy/bar").props["share"], 0.375);
    assert_eq!(node(&view, "copy/count").props["digits"], true);
    assert_eq!(node(&view, "speed").kind, "Metric");
    assert_eq!(node(&view, "speed/label").text(), "Rate");
    assert_eq!(node(&view, "speed/reading").props["style"], "figure");
    assert_eq!(node(&view, "speed/detail").props["style"], "caption");
    assert_eq!(node(&view, "status").kind, "Property");
    assert_eq!(node(&view, "status/reading").label(), "Status");

    let cancel = node(&view, "ask/cancel").callbacks["press"];
    let accept = node(&view, "ask/accept").callbacks["press"];
    assert_ne!(cancel, accept);
    vm.invoke(cancel, &[]).unwrap();
    let next = vm.render(840., 500.).unwrap();
    assert_eq!(node(&next, "status/reading").text(), "Kept");
    assert!(vm.invoke(accept, &[]).is_err());
    vm.invoke(node(&next, "ask/accept").callbacks["press"], &[]).unwrap();
    assert_eq!(vm.state()["decision"], "Archived");
}

#[test]
fn a_saved_check_reads_named_values_and_chooses_each_button() {
    let checks = r#"check reports.archive "Archive or keep the reports" {
        expect screen.has("Archive these reports?")
        expect screen.count("Status") == 1
        expect screen.count("Rate") == 1
        expect screen.count("Copying") == 1
        expect screen.text("Status") == "Waiting"
        expect screen.text("Rate") == "16 MB/s"
        click("Keep")
        expect screen.text("Status") == "Kept"
        click("Archive")
        expect screen.text("Status") == "Archived"
        expect screen.text("Copying progress") == "3 of 8"
        click("Cancel")
        expect screen.text("Copying progress") == "8 of 8"
        expect !screen.has("Cancel")
    }"#;
    runtime(REPORTS, checks).run_check(0).unwrap();
}

#[test]
fn completed_progress_does_not_retain_a_cancel_handler_even_by_id() {
    let app = r#"app Imports {
        state stopped = 0
        view {
            Button("Before", id: "before", press: () => stopped += 1)
            Progress("Finished", 7, 7, () => stopped += 1, id: "finished")
            Progress("Over", 14, 7, () => stopped += 1, id: "over")
            Progress("Empty", 1, 0, () => stopped += 1, id: "empty")
            Button("After", id: "after", press: () => stopped += 1)
            Progress("Early", -2, 7, () => stopped += 1, id: "early")
            Progress("Automatic", 3, 7, id: "auto")
        }
    }"#;
    let mut vm = runtime(app, "");
    let view = vm.render(500., 500.).unwrap();
    for (key, share, count) in [("finished", 1., "7 of 7"), ("over", 1., "7 of 7"), ("empty", 0., "0 of 0"), ("early", 0., "0 of 7")] {
        assert_eq!(node(&view, &format!("{key}/bar")).props["share"], share);
        assert_eq!(node(&view, &format!("{key}/count")).text(), count);
    }
    let buttons = view.walk().filter(|n| n.label() == "Cancel").collect::<Vec<_>>();
    assert_eq!(buttons.len(), 1);
    assert_eq!(buttons[0].key, "early/cancel");
    let before = node(&view, "before").callbacks["press"];
    let after = node(&view, "after").callbacks["press"];
    for id in before + 1..after {
        assert!(vm.invoke(id, &[]).is_err());
    }
    vm.invoke(buttons[0].callbacks["press"], &[]).unwrap();
    assert_eq!(vm.state()["stopped"], 1);
}

#[test]
fn buttons_keep_their_places_but_cannot_act_in_inactive_groups() {
    let app = r#"app Inactive {
        state count = 0
        view {
            Confirmation("Discard?", "Discard", () => count += 1, () => count += 2, disabled: true, id: "locked")
            Section(away: true) {
                Confirmation("Remove?", "Remove", () => count += 1, () => count += 2, id: "hidden")
            }
            Section(disabled: true) { Progress("Search", 1, 2, () => count += 1, id: "scan") }
            Metric("Total", "10", id: "total")
        }
    }"#;
    let view = runtime(app, "").render(400., 300.).unwrap();
    assert!(view.walk().all(|n| n.callbacks.is_empty()));
    assert_eq!(node(&view, "locked/cancel").label(), "Cancel");
    assert_eq!(node(&view, "locked/cancel").props["kind"], "main");
    for key in ["locked/cancel", "locked/accept", "scan/cancel"] {
        assert_eq!(node(&view, key).props["disabled"], true);
    }
    for key in ["hidden/question", "hidden/actions", "hidden/accept", "hidden/cancel"] {
        assert_eq!(node(&view, key).props["away"], true);
    }
    assert!(!view.walk().any(|n| n.key.ends_with("/detail")));
}

#[test]
fn generated_ids_and_allocations_obey_the_same_limits_as_written_controls() {
    let app = r#"app Limits { view { Confirmation("Leave?", "Leave", () => {}, () => {}, id: "ask") } }"#;
    let mut vm = runtime(app, "");
    vm.set_limits(Limits { nodes: 5, ..Default::default() });
    let original = vm.render(400., 300.).unwrap();
    assert_eq!(original.walk().count(), 5);
    vm.set_limits(Limits { nodes: 4, ..Default::default() });
    assert!(vm.render(400., 300.).unwrap_err().limit);
    assert_eq!(vm.last_view(), &original);
    vm.invoke(node(&original, "ask/cancel").callbacks["press"], &[]).unwrap();

    let collision = r#"app Keys { view { Text("Earlier", id: "ask/accept"); Confirmation("Leave?", "Leave", () => {}, () => {}, id: "ask") } }"#;
    assert!(runtime(collision, "").render(400., 300.).unwrap_err().say.contains("same ID"));
    let long = r#"app Keys { view { Property("City", "Lima", id: "x".repeated(2048)) } }"#;
    assert!(runtime(long, "").render(400., 300.).unwrap_err().limit);
    let reading = "a".repeat(16_384);
    let source = format!(r#"app Memory {{ view {{ Property("Report", "{reading}") }} }}"#);
    let mut vm = runtime(&source, "");
    vm.set_limits(Limits { bytes: 24_576, ..Default::default() });
    assert!(vm.render(400., 300.).unwrap_err().limit);
}

#[test]
fn the_buttons_below_a_confirmation_must_fit_the_view_depth_limit() {
    let app = r#"app Nested {
        view { inside(61) }
    }
    view inside(level: Int) {
        if level == 0 {
            Confirmation("Stop?", "Stop", () => {}, () => {}, id: "ask")
        } else {
            Section { inside(level - 1) }
        }
    }"#;
    let view = runtime(app, "").render(420., 320.).unwrap();
    assert_eq!(node(&view, "ask/cancel").label(), "Cancel");
    let error = runtime(&app.replace("inside(61)", "inside(62)"), "").render(420., 320.).unwrap_err();
    assert!(error.limit && error.say.contains("control limit"), "{error}");
}
