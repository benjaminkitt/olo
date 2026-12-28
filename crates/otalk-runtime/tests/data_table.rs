//! Native grids and scripted checks send the same display coordinates.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Limits, Node, Runtime, Stop, View};
use serde_json::{Value as J, json};

fn runtime(app: &str, checks: &str) -> Runtime {
    let p = compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}\n{app}", e.show()));
    Runtime::new(Arc::new(p)).unwrap()
}

fn grid(r: &mut Runtime) -> Node {
    let mut view = r.render(640., 400.).unwrap();
    assert_eq!(view.nodes.len(), 1);
    let n = view.nodes.pop().unwrap();
    assert_eq!(n.kind, "DataTable");
    n
}

fn cells(table: &Node, col: usize) -> Vec<&str> {
    table.children.iter().filter(|n| n.kind == "Row").map(|n| n.children[col].children[0].text()).collect()
}

fn pick(row: i64, column: i64) -> J {
    json!({"phase":"end","row":row,"column":column,"from_row":row,"from_column":column,
        "shift":false,"ctrl":false,"right":false,"twice":false})
}

fn click(r: &mut Runtime, n: &Node, row: i64, col: i64) {
    r.invoke(n.callbacks["pick"], &[pick(row, col)]).unwrap();
}

fn revision(n: &Node) -> u64 {
    n.props["order_revision"].as_u64().unwrap()
}

const ORDERS: &str = r#"app Orders {
    state parcels = [["Pier", "10", "12"], ["Dock", "2", "2"], ["Hall", "2", "2B"]]
    state codes = ["privateA", "privateB", "privateC"]
    state chosen = 0
    state calls = 0
    state search = ""
    state locked = false
    state closed = false
    action choose(i: Int) { chosen = i; calls += 1 }
    action swapRows() {
        parcels = [["Hall", "2", "2B"], ["Pier", "10", "12"], ["Dock", "2", "2"]]
        codes = ["privateC", "privateA", "privateB"]
    }
    action find(text: Text) { search = text }
    action lock() { locked = true }
    action toggle() { closed = !closed }
    view {
        if !closed {
            DataTable(["Place", "Boxes", "Bay"], parcels, id: "grid", name: "Orders",
                keys: codes, query: search, selected: chosen, select: i => choose(i),
                empty: "No orders", disabled: locked)
        }
    }
}"#;

#[test]
fn a_new_set_of_keys_honors_the_requested_source_in_the_retained_sort() {
    let mut r = runtime(
        r#"app Folders {
        state names = ["x", "y"]
        action openOther() { names = ["z", "a"] }
        view { DataTable(["Name"], names.map(item => [item]), keys: names, selected: 0) }
    }"#,
        "",
    );
    let first = grid(&mut r);
    click(&mut r, &first, -1, 0);
    assert_eq!(grid(&mut r).props["selected_row"], 0);
    r.call("openOther", &[]).unwrap();
    let next = grid(&mut r);
    assert_eq!(cells(&next, 0), ["a", "z"]);
    assert_eq!(next.props["selected_record"], 0);
    assert_eq!(next.props["selected_row"], 1);
}

#[test]
fn blank_sizes_follow_numbers_in_either_direction() {
    let mut r = runtime(
        r#"app Files { view {
        DataTable(["Name", "Bytes"], [["Folder", ""], ["File", "100"], ["Empty", "0"], ["Small", "9"], ["Other", " "]])
    } }"#,
        "",
    );
    let first = grid(&mut r);
    assert_eq!(first.props["numeric_columns"], json!([1]));
    click(&mut r, &first, -1, 1);
    let ascending = grid(&mut r);
    assert_eq!(cells(&ascending, 0), ["Empty", "Small", "File", "Folder", "Other"]);
    click(&mut r, &ascending, -1, 1);
    assert_eq!(cells(&grid(&mut r), 0), ["File", "Small", "Empty", "Folder", "Other"]);
}

#[test]
fn sort_uses_one_order_per_column_and_keeps_source_order_on_ties_in_both_directions() {
    let mut r = runtime(ORDERS, "");
    let first = grid(&mut r);
    assert_eq!(first.props["numeric_columns"], json!([1]));
    assert_eq!(first.props["widest"], json!([5, 5, 3]));
    assert_eq!(first.props["sorted_column"], -1);
    assert_eq!(first.props["has_select"], true);
    assert_eq!(first.props["has_keys"], true);
    assert_eq!(first.props["selected"], 0);
    assert_eq!(first.props["selected_record"], 0);
    assert_eq!(first.children[1].children[0].text(), "Boxes");
    click(&mut r, &first, -1, 1);
    let ascending = grid(&mut r);
    assert_eq!(ascending.props["sorted_column"], 1);
    assert_eq!(ascending.props["descending"], false);
    assert_eq!(cells(&ascending, 0), ["Dock", "Hall", "Pier"]);
    assert_eq!(ascending.props["selected_row"], 2);
    assert_eq!(ascending.props["bring_row"], 2);
    assert_eq!(r.state()["calls"], 0);
    assert!(r.invoke(first.callbacks["pick"], &[pick(0, 0)]).is_err());
    click(&mut r, &ascending, -1, 1);
    let descending = grid(&mut r);
    assert_eq!(descending.props["descending"], true);
    assert_eq!(cells(&descending, 0), ["Pier", "Dock", "Hall"]);
    click(&mut r, &descending, -1, 2);
    let mixed = grid(&mut r);
    assert_eq!(mixed.props["descending"], false);
    assert_eq!(cells(&mixed, 2), ["12", "2", "2B"]);
    click(&mut r, &mixed, -1, 0);
    let text = grid(&mut r);
    assert_eq!(cells(&text, 0), ["Dock", "Hall", "Pier"]);
    click(&mut r, &text, 1, 2);
    assert_eq!(r.state()["chosen"], 2);
    assert_eq!(r.state()["calls"], 1);
    let selected = grid(&mut r);
    assert_eq!(selected.props["selected_record"], 2);
    assert_eq!(selected.props["selected_row"], 1);
    r.call("swapRows", &[]).unwrap();
    let replaced = grid(&mut r);
    assert_eq!(replaced.props["selected_record"], 0);
    assert_eq!(replaced.props["selected_row"], 1);
    assert_eq!(replaced.props["sorted_column"], 0);
}

#[test]
fn filtering_searches_all_columns_returns_to_the_top_and_preserves_a_matching_selection() {
    let mut r = runtime(ORDERS, "");
    let first = grid(&mut r);
    click(&mut r, &first, 2, 1);
    grid(&mut r);
    r.call("find", &[json!("2")]).unwrap();
    let all = grid(&mut r);
    assert_eq!(all.props["selected_record"], 2);
    assert_eq!(all.props["selected_row"], 2);
    assert_eq!(all.props["bring_row"], 0);
    assert_eq!(grid(&mut r).props["bring_row"], 0);
    r.call("find", &[json!("  oCk ")]).unwrap();
    let dock = grid(&mut r);
    assert_eq!(dock.props["rows"], 1);
    assert_eq!(dock.props["row_count"], 3);
    assert_eq!(dock.props["selected_record"], 1);
    assert_eq!(dock.props["selected_row"], 0);
    assert_ne!(dock.props["query_revision"], all.props["query_revision"]);
    assert_eq!(cells(&dock, 0), ["Dock"]);
    r.call("find", &[json!("missing")]).unwrap();
    let empty = grid(&mut r);
    assert_eq!(empty.props["rows"], 0);
    assert_eq!(empty.props["value"], "0");
    assert_eq!(empty.props["empty"], "No orders");
    assert_eq!(empty.props["selected_row"], -1);
    assert_eq!(empty.props["selected_record"], -1);
    assert_eq!(empty.props["bring_row"], -1);
    assert!(empty.children.iter().all(|n| n.kind == "Column"));
    assert_eq!(r.state()["calls"], 1);
}

#[test]
fn a_visible_slice_contains_only_requested_cells_and_unadorned_headings() {
    let mut r = runtime(ORDERS, "");
    r.set_visible("grid", 1..2, 1..3);
    let n = grid(&mut r);
    assert_eq!(n.children.len(), 3);
    assert_eq!(n.children[0].key, "grid/heading:1");
    assert_eq!(n.children[0].children[0].text(), "Boxes");
    assert_eq!(n.children[1].children[0].text(), "Bay");
    let row = &n.children[2];
    assert_eq!(row.key, "grid/row:1");
    assert_eq!(row.props["row"], 1);
    assert_eq!(row.children.len(), 2);
    assert_eq!(row.children[1].key, "grid/cell:1:2");
    assert_eq!(row.children[1].props["column"], 2);
    assert_eq!(row.children[1].children[0].text(), "2");
    assert_eq!(row.children[0].children[0].props["digits"], true);
    let wire = serde_json::to_string(&n).unwrap();
    for secret in ["Pier", "Hall", "Dock", "Place", "2B", "privateA", "privateB", "privateC"] {
        assert!(!wire.contains(secret), "The view included {secret}");
    }
    for private in ["headings", "records", "keys", "query"] {
        assert!(!n.props.contains_key(private));
    }
    assert!(!n.callbacks.contains_key("select"));
}

fn reject(_: &Runtime, _: View) -> Result<(), Stop> {
    Err(Stop { say: "The window closed.".into(), func: "".into(), at: Default::default(), expected: false, limit: false })
}

#[test]
fn a_filter_resets_only_the_published_row_range_and_keeps_it_until_the_next_scroll() {
    let mut r = runtime(ORDERS, "");
    r.set_visible("grid", 1..2, 1..3);
    grid(&mut r);
    r.call("find", &[json!("Pier")]).unwrap();
    assert!(r.render_with(640., 400., reject).is_err());
    assert_eq!(r.visible_ranges()["grid"], (1..2, 1..3));
    for _ in 0..2 {
        let n = grid(&mut r);
        assert_eq!(n.children[2].props["row"], 0);
        assert_eq!(n.children[2].children[0].children[0].text(), "10");
        assert_eq!(r.visible_ranges()["grid"], (0..1, 1..3));
    }
    r.call("find", &[json!("")]).unwrap();
    grid(&mut r);
    r.set_visible("grid", 2..3, 0..1);
    assert_eq!(cells(&grid(&mut r), 0), ["Hall"]);
}

#[test]
fn only_a_left_release_can_sort_or_select_and_disabled_tables_retire_their_callbacks() {
    let mut r = runtime(&ORDERS.replace("disabled: locked", "disabled: locked, unsortable: [2]"), "");
    let first = grid(&mut r);
    let id = first.callbacks["pick"];
    for (field, value) in [("phase", json!("start")), ("phase", json!("move")), ("from_row", json!(0)), ("from_column", json!(1)), ("right", json!(true))] {
        let mut event = pick(-1, 0);
        event[field] = value;
        r.invoke(id, &[event]).unwrap();
    }
    click(&mut r, &first, -1, 2);
    assert_eq!(grid(&mut r).props["sorted_column"], -1);
    let table = grid(&mut r);
    let id = table.callbacks["pick"];
    for (field, value) in [("phase", json!("start")), ("phase", json!("move")), ("right", json!(true)), ("column", json!(-1)), ("from_column", json!(-1)), ("from_row", json!(-1))] {
        let mut event = pick(1, 0);
        event[field] = value;
        r.invoke(id, &[event]).unwrap();
    }
    for bad in [J::Null, pick(-2, 0), pick(0, -2), pick(-1, 3), pick(3, 0)] {
        assert!(r.invoke(id, &[bad]).is_err());
    }
    assert_eq!(r.state()["calls"], 0);
    r.call("lock", &[]).unwrap();
    assert!(grid(&mut r).callbacks.is_empty());
    assert!(r.invoke(id, &[pick(1, 0)]).is_err());
    assert_eq!(r.state()["calls"], 0);
}

#[test]
fn saved_checks_can_click_a_heading_and_a_cell_by_their_visible_text() {
    let checks = r#"check sorting "Choose a sorted order" {
        expect screen.text("Orders") == "3"
        click("Boxes")
        click("2", at: 3)
        expect screen.number("Source row") == 2
        expect screen.number("Calls") == 1
    }"#;
    let source = ORDERS.replace(
        "if !closed {",
        r#"
        Text("{chosen}", name: "Source row")
        Text("{calls}", name: "Calls")
        if !closed {"#,
    );
    runtime(&source, checks).run_check(0).unwrap();
}

#[test]
fn internal_selection_survives_reordering_is_local_to_a_window_and_expires_when_removed() {
    let source = ORDERS.replace("selected: chosen, select: i => choose(i),", "");
    let mut left = runtime(&source, "");
    let mut right = runtime(&source, "");
    let first = grid(&mut left);
    assert_eq!(first.props["has_select"], false);
    assert_eq!(first.props["selected_record"], 0);
    click(&mut left, &first, 1, 0);
    left.call("swapRows", &[]).unwrap();
    let second = grid(&mut left);
    assert_eq!(second.props["selected_record"], 2);
    click(&mut left, &second, -1, 1);
    assert_eq!(grid(&mut left).props["selected_row"], 1);
    let other = grid(&mut right);
    assert_eq!(other.props["selected_record"], 0);
    assert_eq!(other.props["sorted_column"], -1);
    left.call("toggle", &[]).unwrap();
    assert!(left.render(640., 400.).unwrap().nodes.is_empty());
    left.call("toggle", &[]).unwrap();
    let fresh = grid(&mut left);
    assert_eq!(fresh.props["sorted_column"], -1);
    assert_eq!(fresh.props["selected_record"], 0);
}

#[test]
fn a_failed_turn_and_an_unpublished_frame_preserve_the_last_good_selection_and_order() {
    let app = ORDERS.replace("calls += 1", "while i == 1 { calls += 1 }");
    let mut r = runtime(&app, "");
    let original = grid(&mut r);
    r.set_limits(Limits { steps: 400, ..Limits::default() });
    assert!(r.invoke(original.callbacks["pick"], &[pick(1, 0)]).unwrap_err().limit);
    r.set_limits(Limits::default());
    assert_eq!(r.state()["chosen"], 0);
    assert_eq!(grid(&mut r).props["selected_row"], 0);

    let mut r = runtime(ORDERS, "");
    let first = grid(&mut r);
    click(&mut r, &first, -1, 0);
    let shown = grid(&mut r);
    r.call("swapRows", &[]).unwrap();
    assert!(r.render_with(640., 400., reject).is_err());
    click(&mut r, &shown, 0, 0);
    assert_eq!(r.state()["chosen"], 1);
}

#[test]
fn invalid_shapes_keys_and_indices_are_rejected_before_publication() {
    for (replace, with) in [
        (r#"["Pier", "10", "12"]"#, r#"["Pier", "10"]"#),
        ("privateC", "privateB"),
        ("privateC", ""),
        ("keys: codes", r#"keys: ["one"]"#),
        ("disabled: locked", "unsortable: [3]"),
        ("disabled: locked", "unsortable: [-1]"),
    ] {
        let mut r = runtime(&ORDERS.replace(replace, with), "");
        let error = r.render(640., 400.).unwrap_err();
        assert!(error.say.contains("DataTable"), "{error}");
        assert!(r.last_view().nodes.is_empty());
    }
}

#[test]
fn scroll_reuses_the_index_while_a_new_scan_obeys_turn_limits_and_cancellation() {
    let app = r#"app Inventory {
        state items = filled(5000, with: ["An unusually long description for an item", "13"])
        view { DataTable(["Name", "Units"], items, id: "stock", value: "In stock") }
    }"#;
    let mut r = runtime(app, "");
    r.set_visible("stock", 0..1, 0..1);
    r.set_limits(Limits { steps: 500, ..Limits::default() });
    assert!(r.render(480., 300.).unwrap_err().limit);
    r.set_limits(Limits::default());
    let first = grid(&mut r);
    assert_eq!(first.props["value"], "In stock");
    assert_eq!(first.props["widest"], json!([32, 5]));
    assert_eq!(first.props["row_count"], 5000);
    assert_eq!(first.children.len(), 2);
    r.set_visible("stock", 4999..5000, 1..2);
    r.set_limits(Limits { steps: 500, ..Limits::default() });
    let last = grid(&mut r);
    assert_eq!(revision(&first), revision(&last));
    assert_eq!(last.children[1].props["row"], 4999);
    assert_eq!(last.children[1].children[0].props["column"], 1);
    r.set_limits(Limits { bytes: 1024, ..Limits::default() });
    assert!(r.render(480., 300.).unwrap_err().limit);
    r.set_limits(Limits::default());
    r.set_cancel(Arc::new(AtomicBool::new(true)));
    assert!(r.invoke(last.callbacks["pick"], &[pick(4999, 1)]).is_err());
    r.set_cancel(Arc::default());
    assert_eq!(grid(&mut r).props["selected_record"], 0);
}

// None of the table inputs are app state. The private window snapshot
// should need only the order and selection to restore this view.
const HANDOFF: &str = r#"app Yard {
    view {
        DataTable(["Tree species", "Height"], [["Tall elm", "4"], ["Tall fir", "12"], ["Tall oak", "1"]],
            id: "trees", keys: ["elm-key", "fir-key", "oak-key"], query: "taLL")
    }
}"#;

fn sorted_window() -> Runtime {
    let mut r = runtime(HANDOFF, "");
    let original = grid(&mut r);
    click(&mut r, &original, -1, 1);
    let ascending = grid(&mut r);
    click(&mut r, &ascending, -1, 1);
    let descending = grid(&mut r);
    click(&mut r, &descending, 2, 0);
    assert_eq!(grid(&mut r).props["selected_record"], 2);
    r
}

#[test]
fn live_transfer_follows_a_record_key_without_exporting_the_table_inputs() {
    let source = sorted_window();
    let snapshot = source.window_state();
    assert_eq!(source.state(), json!({}));
    assert_eq!(snapshot["$otalk"]["version"], 1);
    let position = &snapshot["$otalk"]["tables"]["trees"];
    assert_eq!(position["sort"], json!({"column":1, "descending":true}));
    assert_eq!(position["record"], 2);
    assert!(position["identity"].is_u64());
    let packet = snapshot.to_string();
    for private in ["Tree species", "Height", "Tall", "taLL", "elm-key", "fir-key", "oak-key", "callbacks", "pick"] {
        assert!(!packet.contains(private), "{packet}");
    }
    let reordered = HANDOFF
        .replace(r#"["Tall elm", "4"], ["Tall fir", "12"], ["Tall oak", "1"]"#, r#"["Tall oak", "1"], ["Tall elm", "4"], ["Tall fir", "12"]"#)
        .replace(r#""elm-key", "fir-key", "oak-key""#, r#""oak-key", "elm-key", "fir-key""#);
    let mut target = runtime(&reordered, "");
    target.transfer_window(&source).unwrap();
    let (view, staged) = target.render_shared(640., 400., |r, view| Ok((view, r.window_state()))).unwrap();
    let n = &view.nodes[0];
    assert_eq!(cells(n, 0), ["Tall fir", "Tall elm", "Tall oak"]);
    assert_eq!(n.props["selected_record"], 0);
    assert_eq!(n.props["selected_row"], 2);
    assert_eq!(staged["$otalk"]["tables"]["trees"]["record"], 0);
    assert_eq!(staged, target.window_state());
    assert_ne!(n.callbacks["pick"], source.last_view().nodes[0].callbacks["pick"]);
}

#[test]
fn restored_positions_respect_current_selection_sort_permissions_and_filtered_rows() {
    let snapshot = sorted_window().window_state();
    let restore = |app: &str| {
        let mut r = runtime(app, "");
        r.restore_window(&snapshot).unwrap();
        grid(&mut r)
    };
    let same = restore(HANDOFF);
    assert_eq!(same.props["selected_row"], 2);
    assert_eq!(same.props["sorted_column"], 1);
    assert_eq!(same.props["descending"], true);
    let requested = restore(&HANDOFF.replace("id:", "selected: 1, id:"));
    assert_eq!(requested.props["selected_record"], 1);
    assert_eq!(requested.props["selected_row"], 0);
    let locked = restore(&HANDOFF.replace("id:", "unsortable: [1], id:"));
    assert_eq!(locked.props["sorted_column"], -1);
    assert_eq!(locked.props["selected_record"], 2);
    let filtered = restore(&HANDOFF.replace("taLL", "elm"));
    assert_eq!(filtered.props["selected_record"], 0);
    assert_eq!(filtered.props["selected_row"], 0);
    let missing = restore(&HANDOFF.replace("oak-key", "new-key"));
    assert_eq!(missing.props["selected_record"], 1);
    let empty = restore(r#"app Yard { view { DataTable(["Tree", "Height"], [], id: "trees") } }"#);
    assert_eq!(empty.props["selected_record"], -1);
    assert_eq!(empty.props["sorted_column"], -1);
    let narrow = restore(r#"app Yard { view { DataTable(["Tree"], [["Oak"]], id: "trees") } }"#);
    assert_eq!(narrow.props["selected_record"], 0);
    assert_eq!(narrow.props["sorted_column"], -1);
}

#[test]
fn old_windows_and_hidden_tables_do_not_inherit_a_stale_position() {
    let snapshot = sorted_window().window_state();
    let mut legacy = snapshot.clone();
    legacy["$otalk"].as_object_mut().unwrap().remove("tables");
    let mut r = runtime(HANDOFF, "");
    r.restore_window(&legacy).unwrap();
    let old = grid(&mut r);
    assert_eq!(old.props["sorted_column"], -1);
    assert_eq!(old.props["selected_record"], 0);
    for replacement in ["", "away: true, ", "hidden: true, ", "disabled: true, "] {
        let id = if replacement.is_empty() { String::new() } else { format!(r#"{replacement}id: "trees", "#) };
        let mut r = runtime(&HANDOFF.replace(r#"id: "trees", "#, &id), "");
        r.restore_window(&snapshot).unwrap();
        assert_eq!(grid(&mut r).props["sorted_column"], -1);
        assert!(r.window_state()["$otalk"].get("tables").is_none());
    }
    let mut changed = snapshot;
    changed["$otalk"]["tables"]["trees"] = json!({"sort":{"column":800,"descending":true},"record":900});
    let mut r = runtime(HANDOFF, "");
    r.restore_window(&changed).unwrap();
    assert_eq!(grid(&mut r).props["selected_row"], 0);
}

#[test]
fn a_rejected_window_packet_keeps_the_previous_private_position() {
    let mut r = runtime(ORDERS, "");
    let first = grid(&mut r);
    click(&mut r, &first, -1, 1);
    grid(&mut r);
    let old = r.window_state()["$otalk"]["tables"].clone();
    r.call("find", &[json!("missing")]).unwrap();
    r.render_with(640., 400., |r, view| {
        let state = r.window_state();
        let proposed = &state["$otalk"]["tables"]["grid"];
        assert_eq!(proposed["sort"], old["grid"]["sort"]);
        assert!(proposed["record"].is_null());
        assert_ne!(revision(&view.nodes[0]), revision(&r.last_view().nodes[0]));
        reject(r, view)
    })
    .unwrap_err();
    assert_eq!(r.window_state()["$otalk"]["tables"], old);
}

#[test]
fn a_named_table_keeps_its_sort_across_an_empty_filter_and_live_transfer() {
    let mut r = runtime(ORDERS, "");
    let original = grid(&mut r);
    click(&mut r, &original, -1, 1);
    let ascending = grid(&mut r);
    click(&mut r, &ascending, -1, 1);
    r.call("find", &[json!("missing")]).unwrap();
    let empty = grid(&mut r);
    assert_eq!(empty.props["rows"], 0);
    let state = r.window_state();
    let position = &state["$otalk"]["tables"]["grid"];
    assert_eq!(position["sort"], json!({"column":1, "descending":true}));
    assert!(position["record"].is_null());
    assert!(position["identity"].is_null());
    assert!(position.get("order_revision").is_none());

    let mut next = runtime(&ORDERS.replace("No orders", "No orders found"), "");
    next.transfer_window(&r).unwrap();
    assert_eq!(grid(&mut next).props["rows"], 0);
    next.call("find", &[json!("")]).unwrap();
    let restored = grid(&mut next);
    assert_eq!(restored.props["sorted_column"], 1);
    assert_eq!(restored.props["descending"], true);
    assert_eq!(cells(&restored, 0), ["Pier", "Dock", "Hall"]);
}

#[test]
fn equivalent_arrays_selection_and_press_start_keep_the_same_order_revision() {
    let mut r = runtime(HANDOFF, "");
    let original = grid(&mut r);
    let again = grid(&mut r);
    assert_ne!(original.callbacks["pick"], again.callbacks["pick"]);
    assert_eq!(revision(&original), revision(&again));
    let mut start = pick(1, 0);
    start["phase"] = json!("start");
    r.invoke(again.callbacks["pick"], &[start]).unwrap();
    let pressed = grid(&mut r);
    assert_eq!(revision(&original), revision(&pressed));
    click(&mut r, &pressed, 1, 0);
    let selected = grid(&mut r);
    assert_eq!(selected.props["selected_record"], 1);
    assert_eq!(revision(&original), revision(&selected));
    r.set_visible("trees", 2..3, 1..2);
    assert_eq!(revision(&original), revision(&grid(&mut r)));
}

#[test]
fn a_row_replacement_filter_change_or_reused_id_invalidates_an_old_pick() {
    let mut r = runtime(ORDERS, "");
    let original = grid(&mut r);
    click(&mut r, &original, 2, 1);
    assert_eq!(revision(&grid(&mut r)), revision(&original));
    r.call("find", &[json!("Pier")]).unwrap();
    let pier = grid(&mut r);
    assert_ne!(revision(&pier), revision(&original));
    r.call("find", &[json!("Hall")]).unwrap();
    let hall = grid(&mut r);
    assert_eq!(hall.props["rows"], pier.props["rows"]);
    assert_ne!(revision(&hall), revision(&pier));
    r.call("find", &[json!("")]).unwrap();
    let clear = grid(&mut r);
    assert_ne!(revision(&clear), revision(&original));
    r.call("swapRows", &[]).unwrap();
    let reordered = grid(&mut r);
    assert_ne!(revision(&reordered), revision(&clear));
    r.call("toggle", &[]).unwrap();
    assert!(r.render(640., 400.).unwrap().nodes.is_empty());
    r.call("toggle", &[]).unwrap();
    let reopened = grid(&mut r);
    assert_ne!(revision(&reopened), revision(&reordered));
    r.call("lock", &[]).unwrap();
    assert_ne!(revision(&grid(&mut r)), revision(&reopened));

    let unkeyed = ORDERS.replace("keys: codes, ", "");
    let mut r = runtime(&unkeyed, "");
    let before = grid(&mut r);
    r.call("swapRows", &[]).unwrap();
    assert_ne!(revision(&before), revision(&grid(&mut r)));
}

#[test]
fn identical_cells_do_not_mask_key_heading_sort_direction_or_permission_changes() {
    let app = r#"app Partners {
        state codes = ["first", "second"]
        state titles = ["Office", "City"]
        state locked = [1]
        action exchange() { codes = ["second", "first"] }
        action relabel() { titles = ["Region", "City"] }
        action permit() { locked = [] }
        action restrict() { locked = [0, 1] }
        view { DataTable(titles, [["North", "Seattle"], ["North", "Seattle"]], keys: codes, unsortable: locked) }
    }"#;
    let mut r = runtime(app, "");
    let mut previous = grid(&mut r);
    for action in ["exchange", "relabel", "permit"] {
        r.call(action, &[]).unwrap();
        let next = grid(&mut r);
        assert_ne!(revision(&next), revision(&previous));
        previous = next;
    }
    for descending in [false, true] {
        click(&mut r, &previous, -1, 0);
        let next = grid(&mut r);
        assert_eq!(next.props["descending"], descending);
        assert_ne!(revision(&next), revision(&previous));
        previous = next;
    }
    r.call("restrict", &[]).unwrap();
    let locked = grid(&mut r);
    assert_ne!(revision(&previous), revision(&locked));
    click(&mut r, &locked, -1, 0);
    assert_eq!(revision(&grid(&mut r)), revision(&locked));
}
