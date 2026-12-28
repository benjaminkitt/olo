use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, Stop, View};

fn runtime(app: &str) -> Runtime {
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    Runtime::new(Arc::new(program)).unwrap()
}

fn words(view: &View) -> Vec<&str> {
    view.walk().filter(|n| n.kind == "Text").map(|n| n.text()).collect()
}

#[test]
fn a_smaller_table_shows_its_rows_and_headings_on_the_first_accepted_frame() {
    let mut old = runtime(
        r#"app Arrivals {
        view { DataTable(["Time", "Train"], filled(40, with: ["7:00", "A"]), id: "board", selected: -1) }
    }"#,
    );
    old.set_visible("board", 32..40, 1..2);
    let view = old.render(400., 300.).unwrap();
    assert!(words(&view).contains(&"A"));

    let mut next = runtime(
        r#"app Arrivals {
        view { DataTable(["Station"], [["Bay"], ["Hill"]], id: "board") }
    }"#,
    );
    next.transfer_window(&old).unwrap();
    let rejected = next.render_with(400., 300., |_, view| {
        assert_eq!(words(&view), ["Station", "Bay", "Hill"]);
        Err::<(), _>(Stop { say: "The window closed.".into(), func: "".into(), at: Default::default(), expected: false, limit: false })
    });
    assert!(rejected.is_err());
    assert_eq!(next.visible_ranges()["board"], (32..40, 1..2));
    assert_eq!(words(&next.render(400., 300.).unwrap()), ["Station", "Bay", "Hill"]);
    assert_eq!(next.visible_ranges()["board"], (0..8, 0..1));
}

#[test]
fn an_empty_board_keeps_the_heading_and_room_for_new_records() {
    let mut r = runtime(
        r#"app Board {
        state headings = ["Station"]
        state rows = filled(40, with: ["Bay"])
        action removeHeading() { headings = [] }
        action clear() { headings = ["Station"]; rows = [] }
        action updateBoard() { rows = [["Park"]] }
        view { DataTable(headings, rows, id: "board") }
    }"#,
    );
    r.set_visible("board", 32..40, 0..1);
    r.render(400., 300.).unwrap();
    r.call("removeHeading", &[]).unwrap();
    assert!(r.render(400., 300.).is_err());
    assert_eq!(r.visible_ranges()["board"], (32..40, 0..1));
    r.call("clear", &[]).unwrap();
    assert_eq!(words(&r.render(400., 300.).unwrap()), ["Station"]);
    assert_eq!(r.visible_ranges()["board"], (0..8, 0..1));
    r.call("updateBoard", &[]).unwrap();
    assert_eq!(words(&r.render(400., 300.).unwrap()), ["Station", "Park"]);
}

#[test]
fn reopening_a_table_starts_with_its_new_contents() {
    let mut r = runtime(
        r#"app Trains {
        state openBoard = true
        state stops = filled(40, with: ["Pier"])
        action hideBoard() { openBoard = false }
        action showBoard() { stops = [["Bay"]]; openBoard = true }
        view {
            if openBoard { DataTable(["Station"], stops, id: "board") }
            else { Text("Fetching timetable") }
        }
    }"#,
    );
    r.set_visible("board", 32..40, 0..1);
    r.render(400., 300.).unwrap();
    r.call("hideBoard", &[]).unwrap();
    r.render(400., 300.).unwrap();
    assert!(!r.visible_ranges().contains_key("board"));
    r.call("showBoard", &[]).unwrap();
    assert_eq!(words(&r.render(400., 300.).unwrap()), ["Station", "Bay"]);
}

#[test]
fn a_shorter_data_table_reuses_a_list_or_table_scroller_without_blank_frames() {
    for (previous, columns) in [(r#"Rows(100, id:"board", height:24, row:i=>Text("Stop {i}"))"#, 0..1), (r#"Table(100, 4, id:"board", cell:(i,c)=>Text("Stop {i}"))"#, 2..3)] {
        let mut r = runtime(&format!(
            r#"app Arrivals {{
                state changed = false
                action replaceBoard() {{ changed = true }}
                view {{
                    if changed {{ DataTable(["Station"], [["Bay"]], id:"board", selected:-1) }}
                    else {{ {previous} }}
                }}
            }}"#,
        ));
        r.set_visible("board", 72..80, columns);
        assert!(words(&r.render(400., 300.).unwrap()).contains(&"Stop 72"));
        r.call("replaceBoard", &[]).unwrap();
        for _ in 0..2 {
            assert_eq!(words(&r.render(400., 300.).unwrap()), ["Station", "Bay"]);
            assert_eq!(r.visible_ranges()["board"], (0..8, 0..1));
        }
    }
}

#[test]
fn a_replacement_list_or_grid_keeps_the_shared_scroller_across_frames() {
    for replacement in [r#"Rows(100, id: "board", height: 24, row: i => Text("Stop {i}"))"#, r#"Table(100, 1, id: "board", cell: (i, c) => Text("Stop {i}"))"#] {
        let mut r = runtime(&format!(
            r#"app Arrivals {{
                state simple = false
                action replaceBoard() {{ simple = true }}
                view {{
                    if simple {{ {replacement} }}
                    else {{ DataTable(["Station"], filled(100, with: ["Bay"]), id: "board") }}
                }}
            }}"#,
        ));
        r.set_visible("board", 72..80, 0..1);
        r.render(400., 300.).unwrap();
        r.call("replaceBoard", &[]).unwrap();
        for _ in 0..2 {
            let view = r.render(400., 300.).unwrap();
            assert_eq!(words(&view).first(), Some(&"Stop 72"));
            assert_eq!(words(&view).last(), Some(&"Stop 79"));
        }
    }
}
