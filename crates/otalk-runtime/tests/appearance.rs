//! Native styling options are checked before a view reaches the window.
use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, View};
use serde_json::json;

fn runtime(controls: &str) -> Runtime {
    let app = format!("app Appearance {{\nstate selection = 0\nview {{\n{controls}\n}}\n}}");
    let program = compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{app}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn render(controls: &str) -> View {
    runtime(controls).render(640., 480.).unwrap()
}

fn reject(controls: &str, reason: &str) {
    let error = runtime(controls).render(640., 480.).expect_err(controls);
    assert!(error.say.contains(reason), "{controls}: {error}");
    assert!(error.at.end > error.at.start, "{controls}: {error}");
}

#[test]
fn a_day_track_keeps_local_minutes_and_record_defaults() {
    let view = render(
        r#"DayTrack([
            DaySpan(0, 1),
            DaySpan(start: 1, end: 1439, identity: "work"),
            DaySpan(1439, 1440, free: true)
        ])"#,
    );
    assert_eq!(
        view.nodes[0].props["spans"],
        json!([
            {"start": 0, "end": 1, "identity": "", "free": false},
            {"start": 1, "end": 1439, "identity": "work", "free": false},
            {"start": 1439, "end": 1440, "identity": "", "free": true}
        ])
    );
    assert_eq!(render("DayTrack([])").nodes[0].props["spans"], json!([]));
    let full = render("DayTrack(filled(256, with: DaySpan(0, 1440)))");
    assert_eq!(full.nodes[0].props["spans"].as_array().unwrap().len(), 256);
    reject("DayTrack(filled(257, with: DaySpan(0, 1440)))", "256 spans");
    for pair in ["-1, 1", "0, 1441", "1441, 1440", "0, -1"] {
        reject(&format!("DayTrack([DaySpan({pair})])"), "0 to 1440");
    }
    for pair in ["0, 0", "60, 59", "1440, 1440"] {
        reject(&format!("DayTrack([DaySpan({pair})])"), "end after");
    }
}

#[test]
fn a_row_and_a_span_can_share_a_full_record_id() {
    let view = render(
        r#"let group = "é".repeated(256)
        DayTrack([DaySpan(0, 60, identity: group)])
        ItemList {
            ListItem(identity: group, id: "one") { Text("First") }
            ListItem(identity: group, id: "two") { Text("Next") }
        }"#,
    );
    let identity = &view.nodes[0].props["spans"][0]["identity"];
    assert_eq!(identity.as_str().unwrap().len(), 512);
    for row in &view.nodes[1].children {
        assert_eq!(&row.props["identity"], identity);
    }
    for id in [r#""x".repeated(513)"#, r#""é".repeated(257)"#] {
        reject(&format!("ListItem(identity: {id}) {{}}"), "ListItem.identity");
        reject(&format!("DayTrack([DaySpan(0, 1, identity: {id})])"), "DaySpan.identity");
    }
}

#[test]
fn subject_and_state_names_cross_the_window_boundary_as_text() {
    let view = render(
        r#"Toolbar(subject: .time) { Text("Hours", style: .title, subject: .project) }
        Choices(["Note", "Mail"], selection, change: i => selection = i, presentation: .segments, subjects: [.notes, .mail])
        ItemList {
            ListItem(subject: .task, state: .complete) { Text("Done") }
            EmptyState(subject: .availability) { Text("No free time") }
        }"#,
    );
    let decoded: View = serde_json::from_slice(&serde_json::to_vec(&view).unwrap()).unwrap();
    assert_eq!(decoded, view);
    let first = |kind: &str| decoded.walk().find(|n| n.kind == kind).unwrap();
    assert_eq!(first("Toolbar").props["subject"], "time");
    assert_eq!(first("Text").props["style"], "title");
    assert_eq!(first("Text").props["subject"], "project");
    assert_eq!(first("Choices").props["presentation"], "segments");
    assert_eq!(first("Choices").props["subjects"], json!(["notes", "mail"]));
    assert_eq!(first("ListItem").props["subject"], "task");
    assert_eq!(first("ListItem").props["state"], "complete");
    assert_eq!(first("EmptyState").props["subject"], "availability");
    for subjects in ["[]", "[.notes]", "[.notes, .mail, .task]"] {
        reject(&format!(r#"Choices(["Note", "Mail"], selection, change: i => selection = i, subjects: {subjects})"#), "one subject");
    }
}

#[test]
fn omitted_and_absent_hints_leave_plain_controls_usable() {
    let view = render(
        r#"Bar(0.25)
        Bar(0.25, steps: none, audio: true)
        Bar(0.25, steps: 2, audio: none)
        Bar(0.25, steps: 64, audio: false)
        Choices(["All"], selection, change: i => selection = i)
        Choices(["All"], selection, change: i => selection = i, subjects: none, presentation: none)
        ListItem { Text("Old row") }
        ListItem(identity: none, state: none, subject: none) { Text("No hints") }"#,
    );
    assert!(!view.nodes[0].props.contains_key("steps"));
    assert_eq!(view.nodes[1].props["audio"], true);
    assert_eq!(view.nodes[2].props["steps"], 2);
    assert_eq!(view.nodes[3].props["steps"], 64);
    assert!(!view.nodes[4].props.contains_key("subjects"));
    assert!(view.nodes[5].props["subjects"].is_null());
    assert!(!view.nodes[6].props.contains_key("identity"));
    assert!(view.nodes[7].props["identity"].is_null());
    for steps in [-1, 0, 1, 65] {
        reject(&format!("Bar(0.25, steps: {steps})"), "2 to 64");
    }
    reject("Bar(0.25, steps: 2, audio: true)", "audio");
}

#[test]
fn a_rejected_style_change_preserves_the_last_view_and_its_controls() {
    let mut vm = runtime(
        r#"Choices(["Two", "One"], selection, change: i => selection = i, presentation: .menu)
        Bar(0.5, steps: 2 - selection)"#,
    );
    let before = vm.render(640., 480.).unwrap();
    let change = before.nodes[0].callbacks["change"];
    vm.invoke(change, &[json!(1)]).unwrap();
    assert!(vm.render(640., 480.).unwrap_err().say.contains("2 to 64"));
    assert_eq!(vm.last_view(), &before);
    vm.invoke(change, &[json!(0)]).unwrap();
    assert_eq!(vm.render(640., 480.).unwrap().nodes[1].props["steps"], 2);
}
