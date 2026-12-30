use std::sync::Arc;

use anyhow::Result;
use otalk_examples::demo;
use otalk_lang::{Inputs, compile};
use otalk_runtime::{Node, Runtime, View};
use serde_json::json;

// Version 1 generated these rows on open. A restored window skips that handler.
const V1: &str = r#"
app Departures {
    state query = ""
    state trips: List<List<Text>> = []
    on open {
        let stations = ["Harbor", "Pine Hill", "Meadow", "Bayview", "West End", "Summit"]
        let stops = ["Pier 7", "Elm Park", "Oak Lane", "Lagoon", "Market", "Mill"]
        for slot in 0..<216 {
            let route = slot % 6
            let minutes = 360 + slot * 5
            let status = if slot == 0 { "Boarding" } else if slot % 17 == 5 { "+5 min" } else { "On time" }
            trips.add([clock(minutes), stations[route], status, "{route + 1}", "A{100 + slot}",
                stops[route], clock(minutes + 15 + route * 5), "{4 + slot % 3 * 2}"])
        }
    }
    view {
        Panel {
            Field(query, id: "search", name: "Search", search: true, change: t => query = t)
            DataTable(["Time", "To", "Status", "Track", "Train", "Via", "Arrives", "Cars"],
                trips, query: query, name: "Departures", id: "board", unsortable: [2])
        }
    }
}
fn clock(minutes: Int) -> Text {
    let hour = (minutes / 60) % 24
    let minute = minutes % 60
    "{"{hour}".pad(2, with: "0")}:{"{minute}".pad(2, with: "0")}"
}
"#;

fn node<'a>(view: &'a View, key: &str) -> &'a Node {
    view.walk().find(|n| n.key == key).unwrap_or_else(|| panic!("Missing {key}"))
}

fn cell(view: &View, row: usize, column: usize) -> &Node {
    &node(view, &format!("board/cell:{row}:{column}")).children[0]
}

fn filter(app: &mut Runtime, query: &str) -> Result<View> {
    let change = node(app.last_view(), "search").callbacks["change"];
    app.invoke(change, &[json!(query)])?;
    Ok(app.render(840., 560.)?)
}

fn version_one() -> Result<Runtime> {
    let program = compile(Inputs { app: V1, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    Ok(Runtime::new(Arc::new(program))?)
}

fn select_train(mut app: Runtime) -> Result<Runtime> {
    app.open()?;
    app.render(840., 560.)?;
    filter(&mut app, " a10 ")?;
    // Sort twice by Train, then select the second result, A108.
    for row in [-1, -1, 1] {
        let pick = node(app.last_view(), "board").callbacks["pick"];
        app.invoke(pick, &[json!({"phase":"end","row":row,"column":4,"from_row":row,"from_column":4,"right":false})])?;
        app.render(840., 560.)?;
    }
    assert_eq!(cell(app.last_view(), 1, 4).text(), "A108");
    Ok(app)
}

fn old_board() -> Result<Runtime> {
    let app = select_train(version_one()?)?;
    assert_eq!(cell(app.last_view(), 1, 2).text(), "On time");
    assert_eq!(app.state()["trips"][8][2], "On time");
    Ok(app)
}

fn check_position(view: &View) {
    let board = &node(view, "board").props;
    assert_eq!(node(view, "search").text(), " a10 ");
    assert_eq!(board["row_count"], 216);
    assert_eq!(board["rows"], 10);
    assert_eq!(board["sorted_column"], 4);
    assert_eq!(board["descending"], true);
    assert_eq!(board["selected_row"], 1);
    assert_eq!(board["selected_record"], 8);
    assert_eq!(cell(view, 1, 4).text(), "A108");
}

fn check_upgrade(mut app: Runtime) -> Result<()> {
    let view = app.render(840., 560.)?;
    check_position(&view);
    assert_eq!(cell(&view, 1, 2).props["state"], "error");
    assert_eq!(cell(&view, 1, 2).text(), "Canceled");
    let state = app.state();
    assert_eq!(state["query"], " a10 ");
    assert_eq!(state["trips"][8][2], "On time");
    assert!(state.get("schedule").is_none());
    for (query, count, train, status, state) in [
        (" cAnCeLeD ", 1, "A108", "Canceled", "error"),
        (" cAnCeLlEd ", 1, "A108", "Canceled", "error"),
        ("+5 min", 13, "A309", "+5 min", "warning"),
        ("On time", 201, "A315", "On time", "normal"),
        ("boarding", 1, "A100", "Boarding", "normal"),
    ] {
        let view = filter(&mut app, query)?;
        assert_eq!(node(&view, "board").props["rows"], count);
        assert_eq!(cell(&view, 0, 4).text(), train);
        assert_eq!(cell(&view, 0, 2).text(), status);
        assert_eq!(cell(&view, 0, 2).props["state"], state);
    }
    Ok(())
}

fn departures() -> Result<Runtime> {
    Ok(Runtime::new(Arc::new(demo("departures")?.effective(&[])?.compile(&[])?))?)
}

#[test]
fn a_saved_v1_window_uses_the_new_service_status() -> Result<()> {
    let mut app = departures()?;
    app.restore_window(&old_board()?.window_state())?;
    check_upgrade(app)
}

#[test]
fn a_live_v1_window_uses_the_new_service_status() -> Result<()> {
    let mut app = departures()?;
    app.transfer_window(&old_board()?)?;
    check_upgrade(app)
}

fn check_rollback(mut app: Runtime) -> Result<()> {
    let view = app.render(840., 560.)?;
    check_position(&view);
    assert_eq!(cell(&view, 1, 2).text(), "On time");
    let mut original = version_one()?;
    original.open()?;
    let expected = original.state();
    let actual = app.state();
    for slot in 0..216 {
        assert_eq!(actual["trips"][slot], expected["trips"][slot], "Row {slot}");
    }
    let mut upgraded = departures()?;
    upgraded.transfer_window(&app)?;
    check_upgrade(upgraded)
}

#[test]
fn a_fresh_v2_snapshot_can_reopen_in_v1() -> Result<()> {
    let fresh = select_train(departures()?)?;
    let mut old = version_one()?;
    old.restore_window(&fresh.window_state())?;
    check_rollback(old)
}

#[test]
fn a_fresh_v2_window_can_roll_back_live() -> Result<()> {
    let fresh = select_train(departures()?)?;
    let mut old = version_one()?;
    old.transfer_window(&fresh)?;
    check_rollback(old)
}
