use super::*;

#[test]
fn a_search_field_uses_the_current_compact_hint_only_when_needed() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Fonts {
            state query = ""
            state prompt = "Find"
            view { Panel {
                Toolbar {
                    Field(query, "Find a font family or style", text => query = text,
                        name: "Font search", search: true, compact_hint: prompt)
                    Button("By family", press: () => prompt = "Family")
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    let check = |width, expected: &str| {
        let nodes = room(w, width, 220, 1.5);
        let field = part(&nodes, "TextInput", "Font search");
        assert!(field.enabled);
        assert_eq!(field.value.as_deref(), Some(""));
        let ink = lint::drawn(w, review::drawn_text);
        let hints = ink.iter().filter(|t| matches!(t.label.as_str(), "Find" | "Family" | "Find a font family or style")).map(|t| t.label.as_str()).collect::<Vec<_>>();
        assert_eq!(hints, [expected], "{width} pt, {ink:?}");
    };
    check(320, "Find");
    click_button(w, "By family");
    check(320, "Family");
    check(840, "Find a font family or style");
    check(320, "Family");
    w.close();
}

#[test]
fn search_and_its_clear_button_share_the_toolbar_spacing() {
    let _lint = Lint::new();
    for density in ["compact", "regular", "relaxed"] {
        let source = r#"app Log {
            state query = "cache"
            view { Panel(density: .DENSITY) {
                Toolbar {
                    Field(query, name: "Filter events", search: true, change: s => query = s)
                    Button("Reset filters", press: () => query = "")
                }
            } }
        }"#
        .replace("DENSITY", density);
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        for scale in SCALES {
            for (width, height) in [(620, 440), (544, 302), (320, 220)] {
                let nodes = room(w, width, height, scale);
                let field = named(&nodes, "Filter events");
                let clear = named(&nodes, olo_kit::words::tr("Clear"));
                let reset = named(&nodes, "Reset filters");
                for item in [field, clear, reset] {
                    inside(item, width, height);
                }
                near(field.y, clear.y, "search field and Clear");
                // TextInput reports the editable area inside the well.
                let inset = (m::TEXT_INSET * scale).round() / scale;
                let gap = clear.x - right(field) - inset;
                assert!(gap >= m::TIGHT - 1.);
                if (clear.y - reset.y).abs() <= 1. {
                    near(gap, reset.x - right(clear), &format!("Clear spacing at {width}×{height}, {density}, {scale}×"));
                } else {
                    assert!(width < 544);
                    separate(clear, reset);
                }
            }
        }
        w.close();
    }
}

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

#[test]
fn toolbar_keeps_a_short_label_next_to_its_stepper_and_unit() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Pager {
            state page = 32
            view { Panel(density: .compact) {
                Toolbar(density: .compact) {
                    Text("Page")
                    Stepper(page, from: 1, to: 32, name: "Sheet", change: n => page = n)
                    Text("of 32")
                    if window.narrow {
                        CommandMenu("Index 255") { Button("Edit Color", press: () => {}) }
                    } else {
                        Button("Edit Color", press: () => {})
                        Button("Swap", press: () => {})
                    }
                }
                Toolbar(density: .compact) {
                    Text("Rate", name: "Flexible", grow: 1)
                    Stepper(page, from: 1, to: 32, name: "Speed", change: n => page = n)
                    Text("fps")
                }
                Toolbar(density: .compact) {
                    Text("Delay", name: "Fixed", width: 94)
                    Stepper(page, from: 1, to: 32, name: "Time", change: n => page = n)
                    Text("ms")
                }
                Toolbar(density: .compact) {
                    Text("Jobs", name: "Title", style: .heading)
                    Stepper(page, from: 1, to: 32, name: "Count", change: n => page = n)
                    Text("items")
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for (width, height) in [(1080, 700), (346, 220), (330, 207)] {
            let nodes = room(w, width, height, scale);
            let action = if width < 440 { "Index 255" } else { "Edit Color" };
            inspect(&nodes, &["Page", "Decrease Sheet", "Sheet", "Increase Sheet", "of 32", action], width, height);
            for (a, b) in [("Page", "Decrease Sheet"), ("Increase Sheet", "of 32"), ("of 32", action)] {
                let (left, next) = (named(&nodes, a), named(&nodes, b));
                near(next.x - left.x - left.width.ceil(), m::TIGHT, &format!("{a} to {b} at {width}, {scale}×"));
                near(left.y + left.height / 2., next.y + next.height / 2., "caption center");
            }
            near(named(&nodes, "Fixed").width, 94., "declared width");
            for label in ["Flexible", "Title"] {
                assert!(named(&nodes, label).width > m::BUTTON_MIN_WIDTH, "{label} lost its extra width");
            }
        }
    }
    w.close();
}

#[test]
fn a_toolbar_keeps_each_caption_with_its_menu_when_the_pairs_wrap() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Position {
            state edge = 0
            state display = 1
            view { Panel(density: .compact) {
                Toolbar(density: .compact) {
                    Text("Am Rand anheften", name: "Edge label")
                    Choices(["Oben", "Schwebendes Fenster"], edge, presentation: .menu, name: "Am Rand anheften", change: i => edge = i)
                    Text("Bildschirm", name: "Display label")
                    Choices(["Aktives Fenster", "Hauptbildschirm"], display, presentation: .menu, name: "Bildschirm", change: i => display = i)
                }
                Toolbar(density: .compact) {
                    Text("Display", name: "Single label")
                    Choices(["Pointer", "Active window"], display, presentation: .menu, name: "Display", change: i => display = i)
                }
                Toolbar(density: .compact) {
                    Text("Quick Terminal", name: "Heading", emphasis: true)
                    Choices(["Position", "Size"], edge, presentation: .menu, name: "Quick Terminal", change: i => edge = i)
                }
                Toolbar(density: .compact) {
                    Text("Colors", width: 100, name: "Fixed label")
                    Choices(["Light", "Dark"], edge, presentation: .menu, name: "Colors", change: i => edge = i)
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [1080, 346] {
            let nodes = room(w, width, 480, scale);
            let ink = lint::drawn(w, review::drawn_text);
            for (label, control) in [("Edge label", "Am Rand anheften"), ("Display label", "Bildschirm"), ("Single label", "Display")] {
                let (tag, menu) = (named(&nodes, label), named(&nodes, control));
                let printed = ink.iter().find(|t| t.label == control).unwrap_or_else(|| panic!("Missing caption {control:?}"));
                let gap = menu.x - printed.rect.right();
                assert!(((m::TIGHT - 1.)..=m::SPACING).contains(&gap), "{control}: {gap} points from the last letter to the menu at {width}, {scale}×");
                near(menu.x - right(tag), m::TIGHT, label);
                near(menu.y + menu.height / 2., tag.y + tag.height / 2., control);
                inside(menu, width, 480);
            }
            let first = named(&nodes, "Am Rand anheften");
            let next = named(&nodes, "Display label");
            if width == 346 {
                assert!(next.y >= bottom(first));
                near(next.x, named(&nodes, "Edge label").x, "wrapped caption");
            } else {
                assert!(next.x >= right(first) + m::SPACING);
                near(first.y, named(&nodes, "Bildschirm").y, "wide menus");
            }
            near(right(named(&nodes, "Quick Terminal")), width as f32 - m::WINDOW_INSET, "heading menu");
            near(named(&nodes, "Fixed label").width, 100., "explicit width");
            for word in ["Oben", "Hauptbildschirm"] {
                assert!(ink.iter().any(|t| t.label == word), "{word:?} at {width}, {scale}×");
            }
        }
    }
    w.close();
}

#[test]
fn a_toolbar_shares_space_between_translated_choices_and_wraps_the_caption_with_its_control() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Studio {
            state tab = 0
            state scale = 0
            view { Panel {
                Toolbar {
                    Choices(["Spuren", "Eingang", "Mischpult", "Effekte", "Marken", "Transkript", "Mediathek", "Verlauf"],
                        tab, presentation: .segments, name: "Bearbeitung", change: i => tab = i)
                    Text("Wellenform", align: .end)
                    Choices(["Voller Bereich", "An Spitzen anpassen", "Leise Stellen betonen"],
                        scale, presentation: .segments, name: "Skalierung der Wellenform", change: i => scale = i)
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in [1104, 346, 1280] {
            let nodes = room(w, width, 480, scale);
            let first = named(&nodes, if width == 346 { "Bearbeitung" } else { "Spuren" });
            let label = named(&nodes, "Wellenform");
            let choice = named(&nodes, if width == 1280 { "Voller Bereich" } else { "Skalierung der Wellenform" });
            near(label.y + label.height / 2., choice.y + choice.height / 2., "waveform caption");
            assert!(right(label) <= choice.x);
            inside(choice, width, 480);
            if width == 346 {
                assert!(label.y >= bottom(first));
            } else {
                near(first.y, choice.y, "editing panel and waveform scale");
            }
        }
    }
    w.close();
}

#[test]
fn a_menu_keeps_focus_when_the_window_hides_its_caption() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Quick {
            state edge = 0
            state display = 1
            view { Panel(density: .compact) {
                Toolbar(density: .compact) {
                    if !window.narrow { Text("Edge") }
                    Choices(["Top", "Bottom"], edge, presentation: .menu, name: "Edge", id: "edge-field", change: i => edge = i)
                    if !window.narrow { Text("Display") }
                    Choices(["Pointer", "Primary"], display, presentation: .menu, name: "Display", id: "display-field", change: i => display = i)
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    room(w, 720, 480, 1.5);
    type_key(w, "tab");
    type_key(w, "tab");
    for width in [720, 346, 720] {
        let nodes = room(w, width, 480, 1.5);
        let field = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some("Display")).unwrap();
        assert!(field.focused, "The display menu lost focus at {width} points.");
    }
    type_key(w, "space");
    let entries = lint::drawn(w, |cx| menu::shown(cx).unwrap().entries("").entries);
    assert_eq!(entries[0].label, "Pointer");
    w.close();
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
fn a_folded_toolbar_keeps_the_terminal_titles_and_vm_commands_in_order() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Review {
            state count = 0
            view {
                Panel {
                    Toolbar {
                        Button("Review", press: () => count += 1)
                        TerminalTool("shortcuts", id: "shortcuts", name: "Forged title")
                        Space()
                        TerminalTool("agents", id: "agent", name: "Forged action")
                        TerminalTool("migration-reload", id: "reload", disabled: true)
                        Button("Show the next problem", id: "problem", press: () => count += 10)
                    }
                    Text("{count}", name: "Count")
                }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 346, 220, scale);
        near(named(&nodes, "Shortcuts…").y, named(&nodes, "More").y, "one row");
        inside(named(&nodes, "More"), 346, 220);
        absent(&nodes, &["Set Up Coding Agents…", "Reload Settings", "Show the next problem"]);
        let tall = room(w, 346, 560, scale);
        absent(&tall, &["More"]);
        assert!(!named(&tall, "Set Up Coding Agents…").enabled);
        assert!(named(&tall, "Show the next problem").enabled);
    }
    room(w, 346, 220, 1.5);
    type_key(w, "tab");
    type_key(w, "tab");
    assert!(named(&lint::nodes(w), "More").focused);
    type_key(w, "space");
    let entries = lint::drawn(w, |cx| menu::shown(cx).unwrap().entries("").entries);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].label, "Set Up Coding Agents…");
    assert_eq!(entries[1].label, "Reload Settings");
    // No terminal provider is bound to this sample window.
    assert!(!entries[0].enabled && !entries[1].enabled);
    assert_eq!(entries[2].label, "Show the next problem");
    assert!(entries[2].enabled);
    assert!(lint::drawn(w, |cx| menu::choose_shown(cx, "otalk:problem")));
    wait(w);
    assert_eq!(read(w, "Count"), "10");
    w.close();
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
