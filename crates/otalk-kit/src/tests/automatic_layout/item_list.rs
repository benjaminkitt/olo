use super::*;

const VISITS: &str = r#"app Visits {
    state picked = 0
    view {
        Panel {
            ItemList(id: "visits", name: "Visits", height: 126) {
                ListItem(name: "First visit", selected: picked == 0, press: () => picked = 0) {
                    Text("Union Bay", name: "Site")
                    Text("Sample", style: .caption)
                    Text("2026", name: "Date", digits: true)
                }
                ListItem(name: "With note", selected: picked == 1, press: () => picked = 1) {
                    Column(grow: 1) {
                        Text("Mallard", emphasis: true, name: "Species")
                        Text("By the reeds", style: .caption, name: "Note")
                    }
                    Text("4", digits: true, name: "Count")
                }
                ListItem(name: "No note", selected: picked == 2, press: () => picked = 2) {
                    Column(grow: 1) { Text("Robin", emphasis: true) }
                    Text("21", digits: true)
                }
                ListItem(name: "Last visit", selected: picked == 3, press: () => picked = 3) {
                    Column(grow: 1) {
                        Text("Osprey", emphasis: true)
                        Text("Above the pier", style: .caption)
                    }
                    Text("3", digits: true)
                }
            }
        }
        Commands("Navigate") {
            Button("First", id: "first", press: () => picked = 0)
            Button("Last", id: "last", press: () => picked = 3)
        }
    }
}"#;

#[test]
fn list_selection_reaches_the_well_and_keeps_text_inset() {
    let _lint = Lint::new();
    let hub = open_source(VISITS);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [330, 720] {
            press(w, "otalk:first");
            wait(w);
            let nodes = room(w, width, 320, scale);
            let [well, first, pair, single] = ["Visits", "First visit", "With note", "No note"].map(|name| named(&nodes, name));
            let frame = scroll_frame(scale);
            let check = |row: &UiNode| {
                near(row.x, well.x + frame, "highlight begins at the inner edge");
                near(right(row), right(well) - frame - SCROLL_BAR, "highlight ends before the bar");
            };
            assert_eq!(first.selected, Some(true));
            check(first);
            check(pair);
            near(first.y, well.y + frame, "first highlight");
            near(first.height, 30., "inline date");
            near(pair.height, 48., "captioned row");
            near(single.height, 30., "row without a note");
            near(bottom(first), pair.y, "first two rows meet");
            near(bottom(pair), single.y, "next two rows meet");
            for (row, start, end) in [(first, "Site", "Date"), (pair, "Species", "Count")] {
                row_inset(named(&nodes, start).x, row.x, scale);
                near(right(row) - right(named(&nodes, end)), m::CELL_INSET, "right inset");
            }
            let lines = lint::drawn(w, review::drawn_lines);
            let y = |label| baseline(&lines, label);
            near(y("Mallard"), y("4"), "count on the first baseline");
            near(y("By the reeds") - y("Mallard"), 18., "caption pitch");
            near(y("Robin") - y("By the reeds"), 30., "next name");
            near(y("Robin"), y("21"), "single-line count");
            let ink = lint::drawn(w, review::drawn_text);
            for label in ["2026", "4", "21"] {
                let text = ink.iter().find(|t| t.label == label).unwrap_or_else(|| panic!("Missing {label} at {scale}×, width {width}: {ink:?}"));
                near(right(first) - text.rect.right(), m::CELL_INSET, "painted right edge");
            }

            press(w, "otalk:last");
            wait(w);
            let nodes = lint::nodes(w);
            let last = named(&nodes, "Last visit");
            check(last);
            assert_eq!(last.selected, Some(true));
            near(last.height, 48., "last row fully visible");
            near(bottom(last), bottom(well) - frame, "last highlight");
        }
    }
    w.close();
}

#[test]
fn a_compact_heading_and_its_clickable_rows_share_one_pitch() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Distance {
            state amount = 0
            view { Panel(density:.compact) {
                ItemList(name:"Distances") {
                    Text("Choose an amount", style:.heading)
                    for i in 1..<5 {
                        ListItem(name:"Pick {i}", press:()=>amount=i) { Text("{i} km"); Text("{i * 1000} m", digits:true) }
                    }
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 360, 320, scale);
        let lines = lint::drawn(w, review::drawn_lines);
        let pitch = named(&nodes, "Pick 2").height;
        let mut last = baseline(&lines, "Choose an amount");
        for i in 1..=4 {
            let current = baseline(&lines, &format!("{i} km"));
            near(current - last, pitch, "heading and amounts");
            last = current;
        }
    }
    w.close();
}

#[test]
fn a_short_status_shares_the_date_column_after_a_caption() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Jobs {
            view { Panel(density:.compact) {
                ItemList(name:"Jobs") {
                    ListItem(state:.warning) { Text("Filter"); Text("Sample", style:.caption); Text("3 days late") }
                    ListItem(state:.normal) { Text("Alarm"); Text("Sample", style:.caption); Text("Today") }
                    ListItem(state:.normal) { Text("Dryer"); Text("Sample", style:.caption); Text("15 Feb 2027", digits:true) }
                    ListItem(state:.normal) { Text("Fan"); Text("Demo", style:.caption); Text("Waiting for service") }
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [330, 720] {
            room(w, width, 320, scale);
            let ink = lint::drawn(w, review::drawn_text);
            let captions: Vec<_> = ink.iter().filter(|t| t.label == "Sample").map(|t| t.left).collect();
            assert_eq!(captions.len(), 3);
            near(captions[0], captions[2], "late caption");
            near(captions[1], captions[2], "today caption");
            let end = |label: &str| ink.iter().find(|t| t.label == label).unwrap().rect.right();
            near(end("3 days late"), end("15 Feb 2027"), "late status");
            near(end("Today"), end("15 Feb 2027"), "today status");
            assert!(ink.iter().any(|t| t.label == "Waiting for service"), "longer status was cut at {scale}×");
        }
    }
    w.close();
}

#[test]
fn plain_list_headings_follow_the_first_and_last_text_edges() {
    let _lint = Lint::new();
    check_headings("", "");
    check_headings("", r#"ListItem { Text("Stops") }"#);
}

#[test]
fn list_headings_honor_the_apps_horizontal_padding() {
    let _lint = Lint::new();
    check_headings("(pad_left:20, pad_right:30)", "");
}

fn check_headings(padding: &str, before: &str) {
    let app = r#"app Stops {
            state picked = 0
            view {
                Panel {
                    ListItemPADDING { Text("Site", name:"Site heading", style:.heading); Text("Count", name:"Count heading", style:.heading) }
                    ItemList(name:"Stops") {
                        BEFORE
                        ListItem(press:()=>picked=1, name:"Pier stop") { Text("Pier", name:"Location"); Text("4", name:"Reading", digits:true) }
                    }
                }
            }
        }"#;
    let hub = open_source(&app.replace("PADDING", padding).replace("BEFORE", before));
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [330, 720] {
            let nodes = room(w, width, 320, scale);
            let start = named(&nodes, "Site heading").x;
            let end = right(named(&nodes, "Count heading"));
            let ink = lint::drawn(w, review::drawn_text);
            let title = ink.iter().find(|t| t.label == "Count").unwrap();
            let gap = (end - title.rect.right()) * scale;
            assert!((-0.02..=1.02).contains(&gap), "{gap} pixels after Count at {scale}×");
            if padding.is_empty() {
                near(end, right(named(&nodes, "Reading")), "value heading");
                near(start, named(&nodes, "Location").x, "name heading");
            } else {
                let well = named(&nodes, "Stops");
                near(start - well.x, 20., "explicit start");
                near(right(well) - end, 30., "explicit end");
            }
        }
    }
    w.close();
}

#[test]
fn disabling_a_list_keeps_the_selected_row_and_its_baselines() {
    let _lint = Lint::new();
    let source = VISITS.replace("picked = 0\n", "picked = 1\n").replace("ItemList(id:", "ItemList(disabled: true, id:");
    check_disabled_visits(&source);
    check_disabled_visits(&source.replace("height: 126) {", r#"height: 190) { Form { Text("Filter") }"#));
}

fn check_disabled_visits(source: &str) {
    let hub = open_source(source);
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 720, 320, scale);
        let pair = named(&nodes, "With note");
        let lines = lint::drawn(w, review::drawn_lines);
        near(baseline(&lines, "Mallard"), baseline(&lines, "4"), "disabled count on the title line");
        near(baseline(&lines, "By the reeds") - baseline(&lines, "Mallard"), 18., "disabled caption pitch");
        near(pair.height, 48., "disabled captioned row");
        assert_eq!(pair.role.as_str(), "ListItem");
        assert_eq!(pair.selected, Some(true));
        assert!(!pair.enabled && !pair.clickable);
    }
    w.close();
}

#[test]
fn compact_and_large_list_rows_leave_passive_controls_in_place() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Stops {
            state picked = 0
            view {
                Panel {
                    ItemList(height: 22, name: "One line") {
                        ListItem(name: "Small row", press: () => picked = 1) { Text("Stop"); Text("7", digits: true) }
                    }
                    ItemList(height: 170, name: "Routes") {
                        ListItem(name: "Large row", press: () => picked = 2) {
                            Column(grow: 1) { Text("Pier", size: 20); Text("North", style: .caption) }
                            Text("34", digits: true)
                        }
                        ListItem(name: "Passive") { Text("Service"); Text("62", digits: true) }
                        ListItem(name: "Fixed", height: 36, press: () => picked = 3) { Text("Office") }
                    }
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 390, 410, scale);
        let [list, small, routes, large, passive, fixed] = ["One line", "Small row", "Routes", "Large row", "Passive", "Fixed"].map(|name| named(&nodes, name));
        near(small.height, list.height - 2. * scroll_frame(scale), "short well uses the available hit area");
        let ink = lint::drawn(w, review::drawn_text);
        near(ink.iter().find(|t| t.label == "Stop").unwrap().middle, list.y + list.height * 0.5, "short label centred");
        assert!(large.height >= style::line_row(20.) + style::line_row(style::PLAIN_SIZE) + 2. * m::TIGHT - 1.);
        let lines = lint::drawn(w, review::drawn_lines);
        near(baseline(&lines, "Pier"), baseline(&lines, "34"), "larger name and count");
        row_inset(passive.x, routes.x + scroll_frame(scale), scale);
        near(passive.height, m::CONTROL_HEIGHT, "passive height");
        near(fixed.y - bottom(passive), m::SPACING, "explicit row spacing");
        near(fixed.height, 36., "explicit height");
    }
    w.close();
}

#[test]
fn the_largest_text_on_either_side_sets_the_first_baseline() {
    let _lint = Lint::new();
    let app = r#"app Totals {
        state picked = 0
        view {
            Panel {
                ItemList(name: "Totals") {
                    ListItem(name: "Large name", press: () => picked = 1) {
                        Text("Bay", name: "Large title", size: FONT)
                        Text("2", digits: true)
                    }
                    ListItem(name: "Large number", press: () => picked = 2) {
                        Column(grow: 1) { Text("Pier"); Text("North", style: .caption) }
                        Text("34", name: "Large count", digits: true, size: FONT)
                    }
                    ListItem(name: "Large middle", press: () => picked = 3) {
                        Text("Lake")
                        Text("East", name: "Large label", size: FONT)
                        Text("8", digits: true)
                    }
                }
            }
        }
    }"#;
    for size in [20., 96.] {
        let hub = open_source(&app.replace("FONT", &format!("{size}")));
        let w = &hub.windows[&1];
        for scale in SCALES {
            let nodes = room(w, 720, 690, scale);
            let lines = lint::drawn(w, review::drawn_lines);
            for (name, other, large) in [("Bay", "2", "Large title"), ("Pier", "34", "Large count"), ("Lake", "East", "Large label"), ("Lake", "8", "Large label")] {
                near(baseline(&lines, name), baseline(&lines, other), "first baseline");
                near(named(&nodes, large).height, style::line_row(size), "full height for the largest face");
            }
        }
        w.close();
    }
}

#[test]
fn explicit_column_and_list_spacing_take_precedence_over_automatic_rows() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Stops {
            state picked = 0
            view {
                Panel {
                    ItemList(name: "Custom", height: 190) {
                        ListItem(name: "Spaced", press: () => picked = 1) {
                            Column(grow: 1, gap: 10) {
                                Text("Pier", name: "Place")
                                Text("North", style: .caption, name: "Side")
                            }
                        }
                        ListItem(name: "Aligned", press: () => picked = 2) {
                            Column(grow: 1, align: .start, justify: .end) {
                                Text("Bridge")
                                Text("South", style: .caption)
                            }
                        }
                        ListItem(name: "Fixed label", press: () => picked = 3) { Text("Harbor", shrink: 0) }
                    }
                    ItemList(name: "Compact", density: .compact, height: 80) {
                        ListItem(name: "First stop", press: () => picked = 4) { Text("Market") }
                        ListItem(name: "Last stop", press: () => picked = 5) { Text("Stadium") }
                    }
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 520, 440, scale);
        near(named(&nodes, "Side").y - bottom(named(&nodes, "Place")), 10., "explicit column gap");
        let well = named(&nodes, "Custom");
        for row in ["Spaced", "Aligned", "Fixed label"] {
            row_inset(named(&nodes, row).x, well.x + scroll_frame(scale), scale);
        }
        near(named(&nodes, "Last stop").y - bottom(named(&nodes, "First stop")), m::TIGHT, "compact list spacing");
    }
    w.close();
}

#[test]
fn a_compact_list_shows_the_whole_first_heading_above_the_selection() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Visits {
            state picked = 3
            view {
                Panel {
                    ItemList(id:"visits", name:"Visits", density:.compact) {
                        for i in 0..<4 {
                            ListItem(name:"Day {i}") {
                                Text("Day {i}", style:.heading)
                                DayTrack([DaySpan(540,600,identity:"bay")], name:"Track {i}")
                                Text("1 h 00", digits:true)
                            }
                            ListItem(id:"entry-{i}", name:"Visit {i}", selected:i == picked, press:()=>picked=i) {
                                Text("Pier {i}"); Text("09:00", digits:true)
                            }
                        }
                    }
                }
                Commands("Go") {
                    Button("First", id:"first", press:()=>picked=0)
                    Button("Last", id:"last", press:()=>picked=3)
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let full = room(w, 480, 560, scale);
        let graph = named(&full, "Track 0").height;
        // Eight controls fit once the compact list shares the space
        // between its rows. The first heading must stay with its track.
        let fit = room(w, 480, 289, scale);
        for i in 0..4 {
            near(named(&fit, &format!("Track {i}")).height, graph, "whole track");
            near(part(&fit, "Heading", &format!("Day {i}")).height, m::CONTROL_HEIGHT, "day heading");
            near(named(&fit, &format!("Visit {i}")).height, m::CONTROL_HEIGHT, "entry");
        }
        let narrow = room(w, 480, 192, scale);
        assert_eq!(named(&narrow, "Visit 3").selected, Some(true));
        for (command, first) in [("otalk:first", 0), ("otalk:last", 2)] {
            press(w, command);
            wait(w);
            let nodes = lint::nodes(w);
            for i in first..first + 2 {
                near(part(&nodes, "Heading", &format!("Day {i}")).height, m::CONTROL_HEIGHT, "day after selection");
                near(named(&nodes, &format!("Visit {i}")).height, m::CONTROL_HEIGHT, "entry after selection");
            }
            assert_eq!(nodes.iter().filter(|n| !n.offscreen && matches!(n.role.as_str(), "Heading" | "ListItem")).count(), 4);
        }
    }
    w.close();
}

#[test]
fn seven_lines_fit_above_the_frame_in_a_short_grouped_list() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Cards {
            view { Panel(density:.compact) {
                ItemList(id:"cards",name:"Cards") {
                    Text("Up next", style:.heading)
                    for i in 0..<4 { ListItem(state:.normal) { Text("Card {i}") } }
                    Text("Reviewed", style:.heading)
                    ListItem(state:.complete) { Text("Morning"); Text("Buenos días", emphasis:true) }
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let full = room(w, 480, 560, scale);
        for height in [259, 246] {
            let nodes = room(w, 480, height, scale);
            for name in ["Up next", "Card 0", "Card 3", "Reviewed", "Morning", "Buenos días"] {
                near(named(&nodes, name).height, named(&full, name).height, name);
            }
            near(on(w, |w, _| w.controls.offsets()["cards"].1), 0., "unscrolled first page");
        }
    }
    w.close();
}

#[test]
fn a_compact_page_keeps_every_stepper_whole_at_both_ends() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Servings {
            state count = 4
            view { Panel(density:.compact) {
                Text("Recipes"); Text("Servings")
                ItemList(id:"recipes", name:"Recipes list") {
                    for i in 0..<6 {
                        ListItem {
                            Check(true,label:"Dish {i}")
                            Stepper(count,from:1,to:12,name:"Count {i}",change:n=>count=n)
                        }
                    }
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        room(w, 480, 560, scale);
        let top = room(w, 480, 204, scale);
        let check = |nodes: &[UiNode], first| {
            for i in first..first + 3 {
                for label in ["Dish", "Count", "Decrease Count", "Increase Count"] {
                    near(named(nodes, &format!("{label} {i}")).height, m::CONTROL_HEIGHT, label);
                }
            }
        };
        check(&top, 0);
        let list = named(&top, "Recipes list");
        let at = olo_kit::point(px(list.x + list.width / 2.), px(list.y + list.height / 2.));
        on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(300.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::until_drawn(w, "the bottom of the list", |w, _| w.controls.offsets()["recipes"].1 < -75.);
        check(&lint::nodes(w), 3);
    }
    w.close();
}

#[test]
fn a_wrapped_value_keeps_its_space_and_can_return_to_a_single_line() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Supplies {
            state more = false
            view {
                Panel(density:.compact) {
                    ItemList(name:"Supplies") {
                        for i in 0..<18 {
                            ListItem {
                                Check(false,label:"Item {i}")
                                Text(if more && i == 0 { "One cup of vegetable broth, plus extra to add once the rice is simmering." } else { "One cup" },
                                    name:"Amount {i}", lines:3, align:.end)
                            }
                        }
                    }
                }
                Commands("View") { Button("Toggle", id:"wrap", press:()=>more = !more) }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 330, 289, scale);
        let check = |nodes: &[UiNode]| {
            near(named(nodes, "Item 7").height, m::CONTROL_HEIGHT, "eighth checkbox");
            near(named(nodes, "Amount 7").height, named(nodes, "Amount 0").height, "eighth reading");
        };
        check(&nodes);
        press(w, "otalk:wrap");
        wait(w);
        let wrapped = lint::nodes(w);
        let note = named(&wrapped, "Amount 0");
        assert!(note.height > m::CONTROL_HEIGHT && bottom(note) <= named(&wrapped, "Item 1").y, "{note:?}");
        press(w, "otalk:wrap");
        wait(w);
        check(&lint::nodes(w));
    }
    w.close();
}

#[test]
fn a_long_checkbox_beside_a_stepper_gets_its_natural_height() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Servings {
            state count = 4
            view { Panel(density:.compact) {
                Text("Recipes"); Text("Servings")
                ItemList(name:"Orders") {
                    for i in 0..<6 {
                        ListItem {
                            Check(true,label:if i == 0 { "Butternut squash and red lentil soup with herbs" } else { "Dish {i}" })
                            Stepper(count, from:1, to:12, name:"Count {i}", change:n=>count=n)
                        }
                    }
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let wide = room(w, 720, 204, scale);
        near(named(&wide, "Count 2").height, m::CONTROL_HEIGHT, "third stepper in a wide well");
        let narrow = room(w, 330, 204, scale);
        let label = named(&narrow, "Butternut squash and red lentil soup with herbs");
        assert!(label.height > m::CONTROL_HEIGHT, "{label:?}");
        near(label.y - named(&narrow, "Orders").y - scroll_frame(scale), m::CELL_INSET, "wrapped rows keep the ordinary inset");
        near(named(&narrow, "Count 0").height, m::CONTROL_HEIGHT, "stepper beside the wrapped label");
    }
    w.close();
}

#[test]
fn a_wrapping_row_above_the_selection_keeps_the_requested_trip_in_view() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Arrivals {
            state more = false
            state picked = 0
            view {
                Panel {
                    ItemList(id:"trips", name:"Trips", density:.compact) {
                        for i in 0..<8 {
                            ListItem(id:"trip-{i}", name:"Trip {i}", selected:i == picked, press:()=>picked=i) {
                                Text(if i == 0 && more { "Meet at the east side of the main terminal. Walk along the pier to the yellow shelter at the end." }
                                    else { "Pier {i}" }, name:"Details {i}", lines:3)
                                Text("12", digits:true)
                            }
                        }
                    }
                }
                Commands("Go") {
                    Button("Start", id:"start", press:()=>{ more=false; picked=0 })
                    Button("Expand and select", id:"last", press:()=>{ more=true; picked=7 })
                    Button("Toggle", id:"toggle", press:()=>more = !more)
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        press(w, "otalk:start");
        wait(w);
        let short = room(w, 330, 289, scale);
        near(named(&short, "Trip 7").height, m::CONTROL_HEIGHT, "last trip before wrapping");
        // First select the last trip in the same frame as the change.
        // Then wrap the first row under an unchanged selection.
        for command in ["otalk:last", "otalk:toggle", "otalk:toggle"] {
            press(w, command);
            wait(w);
            let nodes = lint::nodes(w);
            let last = named(&nodes, "Trip 7");
            assert_eq!(last.selected, Some(true));
            near(last.height, m::CONTROL_HEIGHT, "last trip after remeasurement");
        }
        // Once the user scrolls away, remeasurement must not bring it back.
        let small = room(w, 330, 192, scale);
        let list = named(&small, "Trips");
        let at = olo_kit::point(px(list.x + list.width / 2.), px(list.y + list.height / 2.));
        on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(-480.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::until_drawn(w, "the first trip", |w, _| w.controls.offsets()["trips"].1.abs() < 1.);
        assert!(named(&lint::nodes(w), "Details 0").height > m::CONTROL_HEIGHT);
        press(w, "otalk:toggle");
        wait(w);
        let top = lint::nodes(w);
        near(named(&top, "Trip 0").height, m::CONTROL_HEIGHT, "manually revealed trip");
        assert!(top.iter().filter(|n| n.name.as_deref() == Some("Trip 7")).all(|n| n.offscreen));
    }
    w.close();
}

#[test]
fn a_compact_list_keeps_the_visible_job_when_only_the_scale_changes() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Jobs {
            state picked = 0
            view {
                Panel {
                    ItemList(id:"jobs", name:"Jobs", density:.compact) {
                        for i in 0..<64 {
                            ListItem(id:"job-{i}", name:"Job {i}", selected:i == picked, press:()=>picked=i) {
                                Text("Job {i}")
                            }
                        }
                    }
                }
                Commands("Go") { Button("Select job", id:"select", press:()=>picked=55) }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    room(w, 480, 292, 1.);
    press(w, "otalk:select");
    wait(w);
    // At the same window size, each row goes from 28 pt to 43 device
    // pixels. By row 55, the difference is more than one whole row.
    let before = lint::nodes(w);
    near(part(&before, "ListItem", "Job 55").height, m::CONTROL_HEIGHT, "selected job at the lower edge");
    let after = room(w, 480, 292, 1.5);
    let selected = part(&after, "ListItem", "Job 55");
    near(selected.height, m::CONTROL_HEIGHT, "selected job after rescaling");
    assert_eq!(selected.selected, Some(true));

    type_key(w, "tab");
    type_key(w, "down");
    for scale in [1., 1.25, 1.75, 2., 1.5, 1.25, 2., 1.5] {
        let nodes = room(w, 480, 292, scale);
        let list = part(&nodes, "List", "Jobs");
        assert!(list.focused && list.row == Some(56), "{list:?}");
        let cursor = part(&nodes, "ListItem", "Job 56");
        near(cursor.height, m::CONTROL_HEIGHT, "keyboard cursor after rescaling");
        assert_eq!(cursor.selected, Some(false));
        // The same eight whole rows should still fill the well, even
        // when the cursor already fits at the old scroll offset.
        let rows: Vec<_> = nodes.iter().filter(|n| !n.offscreen && n.role == "ListItem").collect();
        assert_eq!(rows.len(), 8, "page at {scale}×: {rows:?}");
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.row, Some(49 + index), "first job at {scale}×");
            near(row.height, m::CONTROL_HEIGHT, "whole job at either edge");
        }
    }

    // Keep a manual scroll away from both the selection and the cursor.
    let nodes = lint::nodes(w);
    let list = part(&nodes, "List", "Jobs");
    let at = olo_kit::point(px(list.x + list.width / 2.), px(list.y + list.height / 2.));
    on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(-4800.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::until_drawn(w, "the top of the job list", |w, _| w.controls.offsets()["jobs"].1.abs() < 1.);
    let top = room(w, 480, 292, 1.);
    near(part(&top, "ListItem", "Job 0").height, m::CONTROL_HEIGHT, "first job after manual scrolling");
    assert!(top.iter().filter(|n| n.role == "ListItem" && matches!(n.row, Some(55 | 56))).all(|n| n.offscreen));

    // A thumb drag can leave a partial row. Preserve that position
    // through a scale change and when the window reopens.
    let bar = part(&top, "ScrollBar", olo_kit::words::tr("Scroll Bar"));
    let from = olo_kit::point(px(bar.x + bar.width / 2.), px(bar.y + 6.));
    let to = olo_kit::point(from.x, from.y + px(2.));
    let left = olo_kit::MouseButton::Left;
    click_at(w, from, left, true);
    on(w, move |_, cx| cx.headless_move(to, Some(left), Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
    click_at(w, to, left, false);
    let dragged = on(w, |w, _| w.controls.offsets()["jobs"].1);
    assert!((-24.0..-4.0).contains(&dragged), "thumb stopped at {dragged}");
    room(w, 480, 292, 1.5);
    near(on(w, |w, _| w.controls.offsets()["jobs"].1), dragged, "free offset after rescaling");
    let saved = on(w, |w, cx| w.save_state(cx)).unwrap();
    w.close();

    let mut restored = Hub::new(hub.options.clone(), Proxy::new(|_| {}));
    restored.open(Some(serde_json::from_str(&saved).unwrap()));
    let w = &restored.windows[&1];
    wait(w);
    room(w, 480, 292, 1.);
    near(on(w, |w, _| w.controls.offsets()["jobs"].1), dragged, "restored free offset");
    w.close();
}

#[test]
fn a_short_list_keeps_the_whole_checkbox_reachable_below_row_padding() {
    let _lint = Lint::new();
    for scale in SCALES {
        let hub = open_source(
            r#"app Shifts {
                state night = false
                view { Panel {
                    ItemList(height:22, name:"Options", id:"options") {
                        ListItem(pad_top:16) { Check(night, label:"Night", change:b=>night=b) }
                    }
                    ItemList(height:22, name:"Other") {
                        ListItem { Check(true, label:"Day") }
                    }
                } }
            }"#,
        );
        let w = &hub.windows[&1];
        let nodes = room(w, 330, 207, scale);
        let list = named(&nodes, "Options");
        let plain = named(&nodes, "Day");
        near(plain.height, named(&nodes, "Other").height - 2. * scroll_frame(scale), "unpadded row");
        let at = olo_kit::point(px(list.x + list.width / 2.), px(list.y + list.height / 2.));
        on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(48.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let end = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        near(named(&end, "Night").height, plain.height, "padded row after scrolling");
        near(on(w, |w, _| w.controls.offsets()["options"].1), -16., "top padding in the scroll range");
        click_button(w, "Night");
        assert_eq!(named(&lint::nodes(w), "Night").checked, Some(true));
        w.close();
    }
}
