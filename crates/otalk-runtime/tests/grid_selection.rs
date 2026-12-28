use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Node, Runtime};
use serde_json::json;

const TRAINS: &str = r#"app Trains {
    state stations = ["Hill", "Park", "Bay"]
    state search = ""
    state chosen = 0
    state calls = 0
    action find(text: Text) { search = text }
    action reorder() { stations = ["Park", "Bay", "Hill"] }
    action selectBay() { chosen = 2 }
    action pick(i: Int) { chosen = i; calls += 1 }
    view {
        DataTable(["Station"], stations.map(s => [s]), id: "trains",
            keys: stations, query: search, select: i => pick(i))
    }
}"#;

fn runtime(app: &str) -> Runtime {
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn grid(r: &mut Runtime) -> Node {
    r.render(400., 300.).unwrap().nodes.pop().unwrap()
}

fn pick(r: &mut Runtime, table: &Node, row: i64) {
    let event = json!({"phase":"end", "row":row, "from_row":row, "column":0, "from_column":0, "right":false});
    r.invoke(table.callbacks["pick"], &[event]).unwrap();
}

#[test]
fn clearing_search_restores_a_hidden_key_after_a_reorder_and_a_live_edit() {
    let mut r = runtime(TRAINS);
    let first = grid(&mut r);
    pick(&mut r, &first, 2);
    r.call("find", &[json!("Park")]).unwrap();
    let park = grid(&mut r);
    assert_eq!(park.props["selected_record"], 1);
    pick(&mut r, &park, -1);
    r.call("reorder", &[]).unwrap();
    assert_eq!(grid(&mut r).props["selected_record"], 0);

    let mut next = runtime(&TRAINS.replace("Station", "Destination"));
    next.transfer_window(&r).unwrap();
    assert_eq!(grid(&mut next).props["selected_record"], 0);
    next.call("find", &[json!("")]).unwrap();
    let clear = grid(&mut next);
    assert_eq!(clear.props["selected_record"], 1);
    assert_eq!(clear.props["selected_row"], 0);
    assert_eq!(next.state()["calls"], 1);
}

#[test]
fn a_new_choice_during_search_replaces_the_hidden_selection() {
    let mut r = runtime(&TRAINS.replace("keys: stations", "selected: chosen"));
    grid(&mut r);
    r.call("find", &[json!("Park")]).unwrap();
    assert_eq!(grid(&mut r).props["selected_record"], 1);
    r.call("selectBay", &[]).unwrap();
    grid(&mut r);
    r.call("find", &[json!("")]).unwrap();
    assert_eq!(grid(&mut r).props["selected_record"], 2);
    assert_eq!(r.state()["calls"], 0);

    r.call("find", &[json!("Hill")]).unwrap();
    let hill = grid(&mut r);
    pick(&mut r, &hill, 0);
    r.call("find", &[json!("")]).unwrap();
    assert_eq!(grid(&mut r).props["selected_record"], 0);
    assert_eq!(r.state()["calls"], 1);
}

#[test]
fn an_explicit_clear_survives_search_sort_and_window_restore() {
    let app = TRAINS.replace("keys: stations", "selected: chosen, keys: stations").replace("chosen = 0", "chosen = -1");
    let mut r = runtime(&app);
    let first = grid(&mut r);
    assert_eq!(first.props["selected_record"], -1);
    pick(&mut r, &first, -1);
    r.call("find", &[json!("a")]).unwrap();
    let filtered = grid(&mut r);
    assert_eq!(filtered.props["rows"], 2);
    assert_eq!(filtered.props["selected_row"], -1);
    let mut next = runtime(&app);
    next.restore_window(&r.window_state()).unwrap();
    let restored = grid(&mut next);
    assert_eq!(restored.props["selected_record"], -1);
    assert_eq!(restored.props["sorted_column"], 0);
    next.call("find", &[json!("")]).unwrap();
    let all = grid(&mut next);
    assert_eq!(all.props["selected_record"], -1);
    assert_eq!(all.props["bring_row"], 0);
    pick(&mut next, &all, 0);
    assert_eq!(next.state()["chosen"], 2);
    assert_eq!(grid(&mut next).props["selected_record"], 2);
}

#[test]
fn clearing_search_brings_a_distant_selection_back_into_view() {
    let mut r = runtime(
        r#"app Trains {
            state query = ""
            state trains: List<List<Text>> = []
            on open { for i in 0..<100 { trains.add(["Train {i}"]) } }
            action find(text: Text) { query = text }
            view { DataTable(["Train"], trains, id: "trains", query: query) }
        }"#,
    );
    r.open().unwrap();
    r.set_visible("trains", 72..80, 0..1);
    let initial = grid(&mut r);
    pick(&mut r, &initial, 78);
    r.call("find", &[json!("Train 0")]).unwrap();
    let filtered = grid(&mut r);
    assert_eq!(filtered.props["rows"], 1);
    assert_eq!(filtered.props["bring_row"], 0);
    r.call("find", &[json!("")]).unwrap();
    let restored = grid(&mut r);
    assert_eq!(restored.props["selected_record"], 78);
    assert_eq!(restored.props["bring_row"], 78);
    assert!(r.visible_ranges()["trains"].0.contains(&78));
    assert!(r.last_view().walk().any(|n| n.text() == "Train 78"));
}

#[test]
fn moving_the_selection_sends_the_destination_rows_without_undoing_a_manual_scroll() {
    let mut r = runtime(
        r#"app Counts {
            state chosen = 78
            state counts: List<List<Text>> = []
            on open { for i in 0..<100 { counts.add(["{100 - i}"]) } }
            action selectSmallest() { chosen = 99 }
            view { DataTable(["Crates"], counts, id: "counts", selected: chosen, select: i => chosen = i) }
        }"#,
    );
    let shown = |n: &Node| n.children.iter().find(|c| c.kind == "Row" && c.props["selected"] == true).and_then(|row| row.props["row"].as_u64());
    r.open().unwrap();
    r.set_visible("counts", 72..80, 0..1);
    let initial = grid(&mut r);
    pick(&mut r, &initial, -1);
    let sorted = grid(&mut r);
    assert_eq!(shown(&sorted), Some(21));
    pick(&mut r, &sorted, 99);
    assert_eq!(shown(&grid(&mut r)), Some(99));
    r.call("selectSmallest", &[]).unwrap();
    assert_eq!(shown(&grid(&mut r)), Some(0));
    r.set_visible("counts", 72..80, 0..1);
    let scrolled = grid(&mut r);
    assert_eq!(scrolled.props["selected_row"], 0);
    assert_eq!(shown(&scrolled), None);
    assert_eq!(r.visible_ranges()["counts"].0, 72..80);
}
