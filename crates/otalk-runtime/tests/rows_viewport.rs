use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, Stop, View};

fn runtime(app: &str) -> Runtime {
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(p)).unwrap()
}

fn chosen(view: &View) -> Option<&str> {
    view.walk().find(|n| n.kind == "ListItem" && n.props.get("selected").and_then(|v| v.as_bool()) == Some(true)).map(|n| n.key.as_str())
}

#[test]
fn a_changed_bring_reveals_a_reordered_item_and_an_unchanged_one_allows_manual_scrolling() {
    let mut r = runtime(
        r#"app Jobs {
        state target = 77
        action rename() { target = 1 }
        action undoRename() { target = 77 }
        view item(i: Int) {
            let id = if i == target { "job-77" } else { "other-{i}" }
            ListItem(id: id, selected: i == target) { Text(id) }
        }
        view { Rows(100, height: 26, id: "jobs", bring: target, row: i => item(i)) }
    }"#,
    );
    r.set_visible("jobs", 72..80, 0..1);
    assert_eq!(chosen(&r.render(330., 207.).unwrap()), Some("job-77"));
    r.call("rename", &[]).unwrap();
    let rejected = r.render_with(330., 207., |_, view| {
        assert_eq!(chosen(&view), Some("job-77"));
        Err::<(), _>(Stop { say: "The window closed.".into(), func: "".into(), at: Default::default(), expected: false, limit: false })
    });
    assert!(rejected.is_err());
    assert_eq!(r.visible_ranges()["jobs"].0, 72..80);
    assert_eq!(r.last_view().nodes[0].props["bring"], 77);
    for _ in 0..2 {
        assert_eq!(chosen(&r.render(330., 207.).unwrap()), Some("job-77"));
    }
    assert_eq!(r.visible_ranges()["jobs"].0, 1..9);
    r.set_visible("jobs", 45..53, 0..1);
    assert_eq!(chosen(&r.render(330., 207.).unwrap()), None);
    assert_eq!(r.visible_ranges()["jobs"].0, 45..53);
    r.call("undoRename", &[]).unwrap();
    assert_eq!(chosen(&r.render(330., 207.).unwrap()), Some("job-77"));
    assert_eq!(r.visible_ranges()["jobs"].0, 70..78);
}

#[test]
fn a_shortened_list_fills_the_final_page_and_keeps_room_when_emptied() {
    let mut r = runtime(
        r#"app History {
        state count = 100
        action shrink() { count = 75 }
        action clear() { count = 0 }
        action refill() { count = 3 }
        view { Rows(count, height: 24, id: "log", row: i => Text("Visit {i}")) }
    }"#,
    );
    r.set_visible("log", 72..80, 0..1);
    r.render(330., 207.).unwrap();
    r.call("shrink", &[]).unwrap();
    let view = r.render(330., 207.).unwrap();
    assert_eq!(r.visible_ranges()["log"].0, 67..75);
    assert_eq!(view.nodes[0].children.len(), 8);
    r.call("clear", &[]).unwrap();
    let empty = r.render(330., 207.).unwrap();
    assert_eq!(r.visible_ranges()["log"].0, 0..8);
    assert!(empty.nodes[0].children.is_empty());
    r.call("refill", &[]).unwrap();
    let v = r.render(330., 207.).unwrap();
    assert_eq!(v.walk().filter(|n| n.kind == "Text").map(|n| n.text()).collect::<Vec<_>>(), ["Visit 0", "Visit 1", "Visit 2"]);
}

#[test]
fn a_list_opens_on_the_last_page_and_can_hand_its_scroller_to_a_table() {
    let mut r = runtime(
        r#"app Orders {
        state table = false
        action next() { table = true }
        view {
            if !table { Rows(100, height: 26, id: "jobs", bring: 99, row: i => Text("Job {i}")) }
            else { Table(100, 1, id: "jobs", cell: (i, c) => Text("Item {i}")) }
        }
    }"#,
    );
    let first = r.render(330., 207.).unwrap();
    assert!(first.nodes[0].children.len() >= 8);
    assert!(first.walk().any(|n| n.text() == "Job 99"));
    r.set_visible("jobs", 72..80, 0..1);
    r.render(330., 207.).unwrap();
    r.call("next", &[]).unwrap();
    for _ in 0..2 {
        assert!(r.render(330., 207.).unwrap().walk().any(|n| n.text() == "Item 72"));
    }
}

#[test]
fn a_removed_list_does_not_leave_a_range_on_a_new_list() {
    let mut r = runtime(
        r#"app Jobs {
        state long = true
        action toggle() { long = !long }
        view {
            if long { Rows(100, height: 26, id: "jobs", bring: 2, row: i => Text("Job {i}")) }
            else { ItemList(id: "jobs") { Text("Vacant") } }
        }
    }"#,
    );
    r.set_visible("jobs", 72..80, 0..1);
    r.render(330., 207.).unwrap();
    r.call("toggle", &[]).unwrap();
    r.render(330., 207.).unwrap();
    assert!(!r.visible_ranges().contains_key("jobs"));
    r.call("toggle", &[]).unwrap();
    let reopened = r.render(330., 207.).unwrap();
    assert!(reopened.walk().any(|n| n.text() == "Job 0"));
    assert!(reopened.walk().any(|n| n.text() == "Job 2"));
}
