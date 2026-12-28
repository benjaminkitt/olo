use super::*;

pub(super) const SCORES: &str = r#"app Scores {
    state team = "north"
    state picks = 0
    state flipped = false
    action choose(k: Text) {
        team = k
        picks += 1
    }
    view {
        Panel {
            if !flipped {
                Breakdown(["North", "East", "West", "South", "Green Lake", "The North Shore Rowing Club and Junior Sailing Team"],
                    [7, 4, 6, 8, 3, 5], groups: ["Red", "Blue", "Red", "Blue", "Gold", "Gold"],
                    keys: ["north", "east", "west", "south", "green", "shore"], unit: "pts",
                    selected_key: team, select_key: k => choose(k), empty: "No scores yet", id: "scores", name: "Scores")
            } else {
                Breakdown(["West side", "North"], [11, 7], groups: ["Gold", "Red"],
                    keys: ["west", "north"], unit: "pts", selected_key: team, select_key: k => choose(k),
                    id: "scores", name: "Scores")
            }
            Text("{team} {picks}", name: "Last pick")
        }
        Commands("Teams") { Button("Reverse", id: "reverse", press: () => flipped = !flipped) }
    }
}"#;

#[test]
fn moving_the_selection_does_not_scroll_the_keyboard_cursor_out_of_view() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Standings {
            state picked = "A"
            state rear = false
            view {
                let order = if rear { ["L","B","C","D","E","F","G","H","I","J","K","A"] }
                    else { ["A","B","C","D","E","F","G","H","I","J","K","L"] }
                Panel {
                    Breakdown(order, [1,1,1,1,1,1,1,1,1,1,1,1], id: "teams", name: "Teams",
                        keys: order, selected_key: picked, select_key: k => picked = k, unit: "")
                    Text(picked, name: "Choice")
                }
                Commands("Order") { Button("Reorder", id: "reorder", press: () => rear = true) }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    room(w, 330, 207, 1.);
    type_key(w, "tab");
    type_key(w, "down");
    assert_eq!(read(w, "Choice"), "A");
    press(w, "otalk:reorder");
    wait(w);
    let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    encloses(named(&nodes, "Teams"), named(&nodes, "B"));
    type_key(w, "enter");
    assert_eq!(read(w, "Choice"), "B");
    w.close();
}

#[test]
fn holding_enter_or_space_in_a_breakdown_only_picks_once() {
    let _lint = Lint::new();
    let hub = open_source(SCORES);
    let w = &hub.windows[&1];
    type_key(w, "tab");
    type_key(w, "enter");
    for key in ["enter", "space", "down"] {
        on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse(key).unwrap(), is_held: true })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
        assert_eq!(read(w, "Last pick"), "north 1");
    }
    type_key(w, "space");
    assert_eq!(read(w, "Last pick"), "west 2");
    w.close();
}

#[test]
fn a_hidden_parent_keeps_all_breakdown_rows_out_of_the_agent_tree() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Scores {
            view {
                Column(hidden: true) {
                    Breakdown(["Private"], [5], groups: ["Other"], unit: "pts", name: "Teams")
                    Breakdown(["Draft"], [8], name: "Storage")
                }
                Text("Public")
            }
        }"#,
    );
    let w = &hub.windows[&1];
    let nodes = room(w, 720, 560, 1.5);
    absent(&nodes, &["Teams", "Other", "Private", "Storage", "Draft"]);
    named(&nodes, "Public");
    w.close();
}

#[test]
fn headings_and_items_share_a_value_column_and_a_single_keyboard_stop() {
    let _lint = Lint::new();
    let hub = open_source(SCORES);
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 1280, 800, scale);
        let red = named(&nodes, "Red");
        let north = named(&nodes, "North");
        let west = named(&nodes, "West");
        assert_eq!(red.value.as_deref(), Some("13 pts"));
        assert_eq!(west.value.as_deref(), Some("6 pts · Red"));
        assert_eq!(north.selected, Some(true));
        assert!(red.y < north.y && north.y < west.y && west.y < named(&nodes, "Blue").y);
        let lines = lint::drawn(w, review::drawn_text);
        let end = |text| lines.iter().find(|line| line.label == text).unwrap().rect.right();
        near(end("13 pts"), end("7 pts"), "subtotal and item amount");
        let short = room(w, 330, 207, scale);
        assert!(named(&short, "North").height < north.height);
        encloses(named(&short, "Scores"), named(&short, "North"));
    }
    type_key(w, "tab");
    type_key(w, "down");
    assert_eq!(read(w, "Last pick"), "north 0");
    press(w, "otalk:reverse");
    wait(w);
    type_key(w, "enter");
    assert_eq!(read(w, "Last pick"), "west 1");
    assert_eq!(named(&lint::nodes(w), "West side").selected, Some(true));
    press(w, "otalk:reverse");
    wait(w);
    type_key(w, "down");
    type_key(w, "space");
    assert_eq!(read(w, "Last pick"), "east 2");
    type_key(w, "end");
    assert_eq!(read(w, "Last pick"), "east 2");
    let last = "The North Shore Rowing Club and Junior Sailing Team";
    assert_eq!(named(&lint::nodes(w), last).value.as_deref(), Some("5 pts · Gold"));
    click_button(w, last);
    assert_eq!(read(w, "Last pick"), "shore 3");
    room(w, 1280, 800, 1.);
    let reduced = room(w, 330, 207, 1.5);
    assert_eq!(named(&reduced, last).selected, Some(true));
    type_key(w, "home");
    type_key(w, "enter");
    assert_eq!(read(w, "Last pick"), "north 4");
    w.close();
}

#[test]
fn read_only_pages_scroll_and_hidden_rows_stay_out_of_the_agent_tree() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Counts {
            view {
                Panel {
                    Breakdown(["First", "A", "B", "C", "D", "E", "F", "G", "Last"],
                        [1, 2, 3, 4, 5, 6, 7, 8, 9], unit: "", name: "Counts")
                    Breakdown(["Private"], [5], hidden: true)
                    Breakdown(["Hidden"], [10], groups: ["Other"], unit: "pts", hidden: true)
                    Breakdown([], [], empty: "No scores yet", name: "Empty scores", value: "0 of 6")
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    let nodes = room(w, 330, 320, 1.5);
    absent(&nodes, &["Private", "Hidden", "Other"]);
    let empty = named(&nodes, "Empty scores");
    assert_eq!(empty.value.as_deref(), Some("0 of 6"));
    encloses(empty, named(&nodes, "No scores yet"));
    assert_eq!(named(&nodes, "First").value.as_deref(), Some("1"));
    type_key(w, "tab");
    type_key(w, "pagedown");
    type_key(w, "end");
    let nodes = lint::nodes(w);
    assert_eq!(named(&nodes, "Last").selected, Some(false));
    assert!(!nodes.iter().any(|n| !n.offscreen && n.name.as_deref() == Some("First")));
    type_key(w, "home");
    assert_eq!(named(&lint::nodes(w), "First").selected, Some(false));
    w.close();
}

#[test]
fn a_second_report_reselects_a_file_but_changes_a_segment_only_once() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Reports {
            state file = 0
            state tab = 0
            state opens = 0
            state changes = 0
            state presses = 0
            view {
                Panel {
                    Breakdown(["Report", "Report"], [222, 330], name: "Sizes",
                        selected: file, select: i => { file = i; opens += 1 })
                    Choices(["Report", "Report"], tab, name: "Reports",
                        change: i => { tab = i; changes += 1 })
                    Button("Report", press: () => presses += 1)
                    Text("{file} {opens} {tab} {changes} {presses}", name: "Selection")
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    room(w, 640, 480, 1.5);
    let click = |role: &str, index| {
        let nodes = lint::nodes(w);
        let item = nodes.iter().filter(|n| n.role == role && n.name.as_deref() == Some("Report")).nth(index).unwrap_or_else(|| panic!("{nodes:#?}"));
        let at = olo_kit::point(px(item.x + item.width * 0.5), px(item.y + item.height * 0.5));
        click_at(w, at, olo_kit::MouseButton::Left, true);
        click_at(w, at, olo_kit::MouseButton::Left, false);
        wait(w);
    };
    click("ListItem", 1);
    click("ListItem", 1);
    assert_eq!(read(w, "Selection"), "1 2 0 0 0");
    click("Segment", 1);
    click("Segment", 1);
    assert_eq!(read(w, "Selection"), "1 2 1 1 0");
    click("Button", 0);
    assert_eq!(read(w, "Selection"), "1 2 1 1 1");
    w.close();
}
