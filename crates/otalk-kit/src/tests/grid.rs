use super::*;

#[test]
fn clearing_a_table_leaves_the_first_row_available_by_keyboard_and_button() {
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("OLO_LANGUAGE", "en").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
    })
    .is_some()
    {
        return;
    }
    let _lint = Lint::new();
    let hub = sample(
        r#"app Deliveries {
            state chosen = 2
            state query = ""
            view {
                Panel {
                    DataTable(["Station"], filled(16, with: ["Park"]), id: "trains", query: query, selected: chosen, select: i => chosen = i)
                    Text("{chosen}", name: "Selection")
                    Button("Clear selection", id: "clear", press: () => chosen = -1)
                    Button("Filter", id: "filter", press: () => query = "Hill")
                }
            }
        }"#,
    );
    let window = &hub.windows[&1];
    let clear = || {
        press(window, "otalk:clear");
        wait(window);
        assert_eq!(read(window, "Selection"), "-1");
        let nodes = lint::nodes(window);
        assert!(nodes.iter().any(|n| n.role == "Row"));
        assert!(!nodes.iter().any(|n| matches!(n.role.as_str(), "Row" | "Cell") && n.selected == Some(true)));
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("First") && n.enabled && n.clickable));
    };

    clear();
    type_key(window, "tab");
    type_key(window, "down");
    assert_eq!(read(window, "Selection"), "0");
    type_key(window, "down");
    assert_eq!(read(window, "Selection"), "1");
    clear();
    type_key(window, "up");
    assert_eq!(read(window, "Selection"), "15");
    clear();
    let shows = |text: &str| lint::nodes(window).iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(text) && !n.offscreen);
    let jump = |button: &str, position: &str| {
        let at = center(window, button);
        for down in [true, false] {
            click_at(window, at, olo_kit::MouseButton::Left, down);
        }
        wait(window);
        assert!(shows(position), "Missing {position} after {button}");
    };
    jump("First", "1 of 16");
    assert_eq!(read(window, "Selection"), "0");
    jump("Last", "16 of 16");

    assert!(olo_kit::words::set("zh-Hans"));
    olo_kit::refresh_all_windows();
    lint::drawn(window, |_| ());
    wait(window);
    assert!(shows("16 / 16"));
    jump("第一行", "1 / 16");
    jump("最后一行", "16 / 16");
    press(window, "otalk:filter");
    wait(window);
    assert!(shows("无匹配项"));
    window.close();
}

#[test]
fn releasing_outside_cancels_a_data_table_click_and_preserves_table_drags() {
    use olo_kit::{MouseButton::Left, point};

    let _lint = Lint::new();
    let hub = sample(
        r#"app Stops {
            state chosen = 0
            state calls = 0
            state span = ""
            action choose(i: Int) { chosen = i; calls += 1 }
            view {
                Column(grow: 1, gap: 8, pad: 12) {
                    Text("Choose a stop")
                    DataTable(["Station"], [["West"], ["East"], ["South"]], id: "stops",
                        grow: 1, selected: chosen, select: i => choose(i))
                    Text("{chosen}/{calls}", name: "Selection")
                    Table(rows: 2, columns: 2, row_height: 24, column_width: 80, grow: 1,
                        cell: (r, c) => Text("Seat {r} {c}"),
                        pick: p => span = "{p.phase} {p.from_row} {p.from_column} {p.row} {p.column}")
                    Text(span, name: "Seats")
                }
            }
        }"#,
    );
    let window = &hub.windows[&1];
    let drag = |from, to| {
        click_at(window, from, Left, true);
        on(window, move |_, cx| cx.headless_move(to, Some(Left), Default::default())).recv_timeout(Duration::from_secs(5)).unwrap();
        click_at(window, to, Left, false);
        wait(window);
    };

    type_key(window, "tab");
    let west = center(window, "West");
    let south = center(window, "South");
    let step = south.y - center(window, "East").y;
    drag(south, point(south.x, south.y + step));
    assert_eq!(read(window, "Selection"), "0/0");
    type_key(window, "down");
    assert_eq!(read(window, "Selection"), "1/1");

    let header = center(window, "Station");
    drag(header, point(header.x, header.y - step));
    assert_eq!(center(window, "West").y, west.y);
    drag(west, south);
    assert_eq!(read(window, "Selection"), "2/2");

    let last = center(window, "Seat 1 1");
    drag(center(window, "Seat 0 0"), point(last.x + px(80.), last.y + px(24.)));
    assert_eq!(read(window, "Seats"), "end 0 0 1 1");
    window.close();
}

#[test]
fn page_keys_follow_filtered_records_after_a_resize_and_reorder() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Routes {
            state stops = timetable()
            state tall = false
            state picked = "Stop 0"
            view {
                Column(grow: 1, gap: 8, pad: 12) {
                    DataTable(["Station"], stops.map(stop => [stop]), id: "board",
                        keys: stops, query: "Stop", height: if tall { 160 } else { 56 },
                        select: i => picked = stops[i])
                    Text(picked, name: "Selection")
                    Button("Expand", id: "expand", press: () => tall = true)
                    Button("Reverse", id: "reverse", press: () => stops = stops.reversed())
                }
            }
        }
        fn timetable() -> List<Text> {
            var result: List<Text> = []
            for i in 0..<12 { result.add("Stop {i}"); result.add("Via {i}") }
            result
        }"#,
    );
    let window = &hub.windows[&1];
    let whole_rows = || lint::nodes(window).iter().filter(|n| n.role == "Cell" && !n.offscreen && n.height >= olo_kit::metrics::CONTROL_HEIGHT - 0.5).count();
    let page = |key, expected| {
        type_key(window, key);
        assert_eq!(read(window, "Selection"), expected);
        assert!(lint::nodes(window).iter().any(|n| n.role == "Cell" && n.selected == Some(true) && !n.offscreen && n.name.as_deref() == Some(expected)));
    };
    type_key(window, "tab");
    assert_eq!(whole_rows(), 1);
    page("pagedown", "Stop 1");
    page("pageup", "Stop 0");

    press(window, "otalk:expand");
    wait(window);
    assert_eq!(whole_rows(), 5);
    page("pagedown", "Stop 4");
    page("pagedown", "Stop 8");
    page("pagedown", "Stop 11");
    page("pageup", "Stop 7");

    press(window, "otalk:reverse");
    wait(window);
    page("pagedown", "Stop 3");
    window.close();
}

#[test]
fn a_data_table_only_accepts_pointer_picks_on_published_cells_and_headings() {
    use olo_kit::MouseButton::Left;

    let _lint = Lint::new();
    let hub = sample(
        r#"app Services {
            state chosen = -1
            state stops = filled(100, with: ["Bay", "South"])
            on open { stops[0] = ["West", "North"] }
            view {
                Column(grow: 1) {
                    DataTable(["Station", "Route"], stops, id: "board", grow: 1, select: i => chosen = i)
                    Text("{chosen}", name: "Selection")
                }
            }
        }"#,
    );
    let window = &hub.windows[&1];
    let cell = center(window, "West");
    let heading = center(window, "Station");
    // The worker has returned a slice for the thumb's previous position.
    let slice = |rows, columns| {
        on(window, move |w, cx| w.visible("board", rows, columns, cx));
        wait(window);
    };
    click_at(window, cell, Left, true);
    slice(72..80, 0..2);
    assert!(!lint::nodes(window).iter().any(|n| n.role == "Cell" && !n.offscreen));
    click_at(window, cell, Left, false);
    wait(window);
    assert_eq!(read(window, "Selection"), "-1");
    slice(0..8, 1..2);
    assert!(!lint::nodes(window).iter().any(|n| n.name.as_deref() == Some("Station")));
    for point in [heading, cell] {
        click_at(window, point, Left, true);
        click_at(window, point, Left, false);
        wait(window);
    }
    slice(0..8, 0..2);
    assert_eq!(center(window, "West").y, cell.y);
    assert_eq!(read(window, "Selection"), "-1");
    click_at(window, cell, Left, true);
    click_at(window, cell, Left, false);
    wait(window);
    assert_eq!(read(window, "Selection"), "0");
    type_key(window, "ctrl-end");
    assert_eq!(read(window, "Selection"), "99");
    window.close();
}
