use super::*;

const LOG: &str = r#"app Log {
    state page = 1
    view { Workspace(balance: .even) {
        Toolbar(scope: .list) {
            Button("Outings", press: () => {})
            Text("Union Bay", style: .heading, name: "Site")
            Text("23 Dec 2026", name: "Date")
            Text("Sample", style: .caption)
            Text("34 birds", name: "Birds")
            Choices(["Sightings", "Totals"], page, name: "Show", change: i => page = i)
            Button("New Sighting", short: "New", press: () => {})
        }
        Pane(.list) { ItemList(name: "Log") { ListItem { Text("Mallard") } } }
    } }
}"#;

#[test]
fn a_toolbar_uses_its_gaps_before_shortening_the_site_heading() {
    let _lint = Lint::new();
    let hub = open_source(LOG);
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [720, 663, 840] {
            let nodes = room(w, width, 560, scale);
            let first = named(&nodes, "Outings");
            let site = named(&nodes, "Site");
            let gap = site.x - right(first);
            assert!(gap >= m::TIGHT - 1.);
            if width >= 720 {
                near(gap, m::SPACING, "wide toolbar gap");
            }
            for name in ["Site", "Date", "Birds", "Sightings", "Totals", "New Sighting"] {
                let item = named(&nodes, name);
                near(item.y, first.y, name);
                inside(item, width, 560);
            }
            assert_eq!(named(&nodes, "Totals").selected, Some(true));
            let ink = lint::drawn(w, review::drawn_text);
            assert!(ink.iter().any(|t| t.label == "Union Bay"), "The site was shortened at {width} pt, {scale}×");
        }
    }
    w.close();
}

#[test]
fn a_toolbar_respects_the_declared_heading_width_and_density() {
    let _lint = Lint::new();
    for source in [
        LOG.replace("style: .heading", "style: .heading, width: 61"),
        LOG.replace("scope: .list", "scope: .list, density: .regular"),
        LOG.replace("balance: .even", "balance: .even, density: .regular"),
    ] {
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        let nodes = room(w, 663, 560, 1.25);
        let site = named(&nodes, "Site");
        let gap = site.x - right(named(&nodes, "Outings"));
        assert!((gap - m::SPACING).abs() < 0.1, "The toolbar gap changed to {gap}");
        if source.contains("width: 61") {
            near(site.width, 61., "declared heading width");
        }
        w.close();
    }
}

const BROWSER: &str = r#"app Browser {
    state count = 0
    view {
        Panel {
            Toolbar {
                Button("Volumes", press: () => count = 0)
                Button("Nach oben", disabled: count == 0, press: () => count -= 1)
                Space()
                Button("Sammler", selected: count == 0, press: () => count = 2)
                Button("Neu untersuchen", press: () => count += 1)
            }
            ItemList {
                ListItem { Text("Musik"); Text("224 KB") }
                ListItem { Text("Fotos"); Text("12 KB") }
            }
        }
    }
}"#;

#[test]
fn translated_toolbar_preserves_the_first_rows_of_a_short_window() {
    let _lint = Lint::new();
    for source in [BROWSER.to_owned(), BROWSER.replace(r#""Nach oben","#, r#""Nach oben", short: "↑","#)] {
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        let labels = ["Volumes", "Nach oben", "Sammler", "Neu untersuchen"];
        for scale in SCALES {
            for width in [840, 346, 360, 408, 720] {
                let nodes = room(w, width, 220, scale);
                let first = named(&nodes, labels[0]);
                let mut edge = 0.;
                for label in labels {
                    let button = named(&nodes, label);
                    near(button.y, first.y, "translated toolbar tops");
                    near(button.height, m::CONTROL_HEIGHT, "full click height");
                    assert!(button.x >= edge && right(button) <= width as f32, "{label}, {button:?}");
                    edge = right(button) + m::TIGHT - 1.;
                }
                assert!(!named(&nodes, labels[1]).enabled);
                assert_eq!(named(&nodes, labels[2]).selected, Some(true));
                near(right(named(&nodes, labels[3])), width as f32 - first.x, "trailing toolbar edge");
                let ink = lint::drawn(w, review::drawn_text);
                for label in labels {
                    if label == labels[1] && source.contains('↑') && width == 360 {
                        assert!(ink.iter().any(|t| t.label == "↑"));
                    } else if width >= 720 || label != labels[1] || !source.contains('↑') {
                        assert!(ink.iter().any(|t| t.label == label), "{width}, {scale}, {label}");
                    }
                }
                assert!(named(&nodes, "Musik").y > bottom(first));
                assert!(bottom(named(&nodes, "Fotos")) <= 220.);
            }
        }
        click_button(w, "Neu untersuchen");
        assert!(named(&lint::nodes(w), labels[1]).enabled);
        w.close();
    }
}

#[test]
fn a_short_window_keeps_overflow_commands_in_a_keyboard_menu() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Inspections {
        state count = 0
        view {
            Panel {
                Toolbar(name: "Folders") {
                    Button("Open", press: () => count = 2)
                    Space()
                    Button("Go to the enclosing folder of this item", id: "up", disabled: count != 1, press: () => count -= 1)
                    Button("Show everything in the Collector", id: "items", selected: count != 1, disabled: count >= 10, press: () => count = 1)
                    Button("Scan the current folder again", id: "rescan", disabled: count >= 10, press: () => count += 10)
                }
                Text("{count}", name: "Count")
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 360, 220, scale);
        let open = named(&nodes, "Open");
        let menu = named(&nodes, "More");
        near(open.y, menu.y, "overflow menu top");
        assert!(right(open) + m::TIGHT <= menu.x + 1.);
        assert!(right(menu) <= 360. - m::WINDOW_INSET + 1.);
        absent(&nodes, &["Go to the enclosing folder of this item", "Scan the current folder again"]);
        let wide = room(w, 840, 560, scale);
        absent(&wide, &["More"]);
        assert!(named(&wide, "Scan the current folder again").enabled);
    }
    room(w, 360, 220, 1.5);
    type_key(w, "tab");
    type_key(w, "tab");
    assert!(named(&lint::nodes(w), "More").focused);
    type_key(w, "space");
    let entries = lint::drawn(w, |cx| menu::shown(cx).unwrap().entries("").entries);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].label, "Go to the enclosing folder of this item");
    assert!(!entries[0].enabled);
    assert!(entries[1].checked);
    assert!(lint::drawn(w, |cx| menu::choose_shown(cx, "otalk:rescan")));
    wait(w);
    assert_eq!(read(w, "Count"), "10");
    assert!(named(&lint::nodes(w), "More").enabled);
    click_button(w, "More");
    let entries = lint::drawn(w, |cx| menu::shown(cx).unwrap().entries("").entries);
    assert_eq!(entries.len(), 3);
    assert!(entries[1].checked);
    assert!(entries.iter().all(|entry| !entry.enabled));
    lint::drawn(w, |cx| menu::put_away(cx));
    w.close();
}

#[test]
fn toolbar_overflow_accounts_for_margins_and_panel_padding() {
    let _lint = Lint::new();
    let source = r#"app Dispatch {
        state count = 0
        view {
            Panel {
                Toolbar {
                    Button("AA", press: () => count = 0)
                    Button("BB", press: () => count = 1)
                    Button("CC", press: () => count = 2)
                    Button("DD", margin_right: 20, press: () => count = 3)
                    Button("Show everything in the Collector", press: () => count = 4)
                    Button("Scan the current folder again", press: () => count = 5)
                }
                ItemList { ListItem { Text("Music") } }
            }
        }
    }"#;
    for code in [
        source.to_owned(),
        source.replace("margin_right: 20, ", "").replace("Toolbar {", "Toolbar(pad_x: 10) {"),
        source.replace("margin_right: 20, ", "").replace("Button(\"DD\"", "Space(margin_right: 20); Button(\"DD\""),
    ] {
        let hub = open_source(&code);
        let w = &hub.windows[&1];
        for scale in SCALES {
            let nodes = room(w, 330, 220, scale);
            near(named(&nodes, "AA").y, named(&nodes, "More").y, "commands on a single line");
            let wide = room(w, 840, 560, scale);
            absent(&wide, &["More"]);
        }
        w.close();
    }
}
