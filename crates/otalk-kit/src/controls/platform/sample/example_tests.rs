#[test]
fn activity_preview_wraps_the_selected_readings_and_follows_the_tile_labels() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, View as _, agent, lint, px, size, style, words::tr};
    use otalk_lang::{Inputs, compile};
    use std::sync::Arc;

    let _lint = lint::Lint::new();
    let app = r#"app Notebook {
        state rendering = false
        state captions = true
        state legends = true
        view {
            Panel(pad: 0) {
                Toolbar {
                    Button("Rendering", id: "render", press: () => rendering = true)
                    Button("Captions", id: "captions", press: () => captions = !captions)
                    Button("Legends", id: "legends", press: () => legends = !legends)
                }
                MonitorModel("Overview", ["Overview", "GPU", "CPU", "Memory"], id: "monitor") {
                    MonitorNavigation()
                    ReadingGrid(columns: 3) {
                        if rendering { ResourceTile("GPU", caption: captions, legend: legends) }
                        ResourceTile("CPU", caption: captions, legend: legends)
                        ResourceTile("Memory", caption: captions, legend: legends)
                    }
                    BusyProcesses(rows: 6)
                }
            }
        }
    }"#;
    let program = Arc::new(compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let mut desktop = Desktop::new("olo.otalk.preview", "Notebook", move || Ok(otalk_runtime::Runtime::new(program.clone())?))
        .preview()
        .size(900., 412.)
        .access(|| panic!("The picture requested access"), |_| panic!("The picture opened the permission panel"));
    desktop.isolate_preview();
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    let choose = |key: &'static str| {
        lint::drawn(window, move |cx| {
            cx.update_main_view(|w: &mut super::Window, cx| {
                assert!(w.controls.platform.state(cx).is_null());
                assert!(w.command(key, cx));
            })
            .unwrap();
        });
    };
    let graphs = || lint::drawn(window, |cx| agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Graph" && !n.offscreen).collect::<Vec<_>>());
    lint::until_drawn(window, "CPU and Memory", |_, cx| cx.agent_nodes().iter().filter(|n| n.role == "Graph").count() == 2);
    assert_eq!(graphs().iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>(), ["CPU", tr("Memory")]);
    choose("otalk:render");
    let labels = |caption: bool, legend: bool| {
        lint::until_drawn(window, "the selected GPU details", move |_, cx| {
            let key = format!("{} {}", tr("Busy"), style::percent(18., 1));
            let has = |s: &str| cx.agent_nodes().iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|v| v.as_str() == s) && !n.enabled && !n.clickable);
            cx.agent_nodes().iter().filter(|n| n.role == "Graph").count() == 3 && has("Integrated graphics · Example") == caption && has(&key) == legend
        });
    };
    labels(true, true);
    let cards = graphs();
    assert_eq!(cards.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>(), ["GPU", "CPU", tr("Memory")]);
    assert!(cards.iter().all(|n| !n.enabled && !n.clickable && n.value.is_some()));
    assert!(cards[0].y == cards[1].y && cards[0].x + cards[0].width <= cards[1].x);
    assert!(cards[2].x == cards[0].x && cards[2].y >= cards[0].y + cards[0].height);
    choose("otalk:captions");
    labels(false, true);
    choose("otalk:legends");
    labels(false, false);
    lint::drawn(window, |cx| cx.resize_window(size(px(360.), px(220.))));
    lint::until_drawn(window, "the narrow overview", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(360.));
    let narrow = graphs();
    assert_eq!(narrow.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>(), ["GPU", "CPU", tr("Memory")]);
    assert!(narrow.windows(2).all(|w| w[0].y + w[0].height <= w[1].y));
    window.close();
    Ok(())
}

#[test]
fn a_checked_tables_example_shows_count_first_and_the_pivot_controls_in_the_preview() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, View as _, agent, lint, words::tr};
    use otalk_check::{Fixture, Step};
    use otalk_package::{Layer, Package};
    use std::{path::Path, sync::Arc};

    let _lint = lint::Lint::new();
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tables = Package::open(here.join("../otalk-examples/history/tables-v2"))?;
    let layer = Layer::open(here.join("../../data/otalk/layers/tables-analysis.otalk"))?;
    let program = Arc::new(tables.effective(&[layer])?.compile(&[])?);
    let fixture = Fixture { width: 904., height: 596., ..Default::default() };
    let steps = [Step::Click { key: "count-first".into() }, Step::Command { key: "inspector".into(), action: "change".into(), args: vec![2.into()] }];
    let clock = fixture.clock;
    let mut desktop =
        Desktop::cancellable("olo.otalk.preview", "Tables", move |stop| otalk_check::interactive_example(program.clone(), &fixture, &steps, &[], stop)).clock(clock).size(748., 420.).preview();
    desktop.isolate_preview();
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];

    // A successful script check can find these parts even when the painter
    // omits them. Wait for the script, then read what the window actually drew.
    let check = |count_first: bool| {
        let key = if count_first { "analysis-groups" } else { "quick-sum" };
        lint::until_drawn(window, key, move |w, _| w.component_node(key).is_some());
        let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
        let find = |role: &str, name: &str| nodes.iter().find(|n| !n.offscreen && n.role == role && n.name.as_deref() == Some(name));
        let sheet = find("Image", "Spreadsheet").expect("the preview surface");
        let part = |role: &str, name: &str| {
            let n = find(role, name).unwrap_or_else(|| panic!("Missing {role} {name} in {nodes:#?}"));
            assert!(!n.clickable && !n.focused && (role != "Button" || !n.enabled), "{n:?}");
            assert!(n.width > 0. && n.height > 0. && n.x >= sheet.x && n.y >= sheet.y, "{n:?}");
            assert!(n.x + n.width <= sheet.x + sheet.width + 1. && n.y + n.height <= sheet.y + sheet.height + 1., "{n:?}");
            n
        };
        let action = part("Button", tr(if count_first { "Count" } else { "Sum" }));
        let formula = part("Label", "=A1*B1");
        let cell = part("Label", "C1");
        let selected = part("Cell", "C1");
        assert_eq!(selected.selected, Some(true));
        assert_eq!(selected.value.as_deref(), Some("48"));
        let next = part("Cell", "D1");
        assert!(next.value.is_none() && next.selected == Some(false) && !next.enabled);
        let tabs = part("Label", "Sheet1");
        let last = nodes.iter().filter(|n| n.role == "Cell" && !n.offscreen).map(|n| n.y + n.height).fold(0.0, f32::max);
        assert!(last <= tabs.y && tabs.y - last < selected.height, "The grid ends at {last} but the tabs start at {}", tabs.y);
        let result = part("Label", "48");
        let column = part("Label", tr("Column"));
        if count_first {
            assert!(action.x + action.width <= formula.x && formula.x + formula.width <= cell.x);
            assert!(result.x + result.width <= tabs.x);
            let pivot = part("Label", tr("Pivot Table"));
            let create = part("Button", tr("Create Pivot Table"));
            assert!(pivot.y + pivot.height <= create.y && create.y + create.height <= column.y);
        } else {
            assert!(cell.x + cell.width <= formula.x && formula.x + formula.width <= action.x);
            assert!(tabs.x + tabs.width <= result.x);
            assert!(find("Label", tr("Pivot Table")).is_none() && find("Button", tr("Count")).is_none());
        }
    };
    check(true);
    lint::drawn(window, |cx| {
        cx.update_main_view(|w: &mut super::Window, cx| {
            assert!(w.controls.platform.state(cx).is_null());
            assert!(!w.command("save", cx));
            assert!(w.command("otalk:usual-order", cx));
        })
        .unwrap();
    });
    check(false);
    window.close();
    Ok(())
}

// A person compares the two versions to see what a change does. This change
// adds only ordinary controls, and both pictures used to look the same.
#[test]
fn the_comparison_shows_a_change_that_adds_only_ordinary_controls() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, lint, px, size};
    use otalk_check::Fixture;
    use otalk_package::{Layer, Package};
    use std::{path::Path, sync::Arc};

    const KEYS: &str = "Open ⌘O   Save ⌘S   Undo ⌘Z   Redo ⇧⌘Z   Bold ⌘B   Italic ⌘I   Underline ⌘U";
    let _lint = lint::Lint::new();
    let package = Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/tables"))?;
    let change = Layer::parse(&format!(
        r#"// @layer {{"id":"keys","name":"Keys","app":"tables","origin":"local","version":1,"host":[1,1],"base":[3,3]}}
// @add matching-colors
state matched = false
// @replace formula-line
view formulaLine(aggregate: Text, help: Bool, colors: Bool) for lines tables.layout, tables.formulas {{
    Text("{KEYS}", id: "keys")
    Row(id: "entry") {{
        Button("Reset Colors", id: "reset-colors", press: () => matched = false)
        Check(matched, label: "Match colors", id: "match", change: on => matched = on)
        FormulaBar(completion: help, references: colors, grow: 1, id: "formula")
        FormulaAction(aggregate, id: "quick-{{aggregate}}")
    }}
}}
"#
    ))?;
    for (layers, added) in [(vec![], false), (vec![change], true)] {
        let program = Arc::new(package.effective(&layers)?.compile(&[])?);
        let fixture = Fixture { width: 748., height: 420., ..Default::default() };
        let mut desktop = Desktop::comparison("olo.otalk.preview", "Tables", move |stop| {
            let (app, _, drafts) = otalk_check::interactive_example_with_effects(program.clone(), &fixture, &[], &[], stop)?;
            Ok((app, drafts))
        })
        .size(748., 420.);
        desktop.isolate_preview();
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "the sheet", |w, _| w.component_node("cells").is_some());
        // The whole line of keys fits the first width and ends in an
        // ellipsis at the second. It is there at both.
        for width in [748., 368.] {
            lint::drawn(window, move |cx| cx.resize_window(size(px(width), px(420.))));
            lint::until_drawn(window, "the resized sheet", move |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(width));
            let nodes = lint::nodes(window);
            let sheet = nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some("Spreadsheet")).expect("the sample");
            let line = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(KEYS));
            assert_eq!(line.is_some(), added, "at {width}");
            let Some(line) = line else { continue };
            assert!(line.x >= sheet.x && line.x + line.width <= sheet.x + sheet.width + 1., "{line:?} in {sheet:?}");
            for (role, name) in [("Button", "Reset Colors"), ("CheckBox", "Match colors")] {
                let part = nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("{name} is missing at {width}"));
                assert!(!part.enabled && !part.clickable && part.y >= line.y + line.height, "{part:?}");
            }
        }
        window.close();
    }
    Ok(())
}

#[test]
fn the_rex_preview_keeps_the_vault_link_at_the_requested_edge() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, agent, lint, metrics as m, px, size, words::tr};
    use otalk_check::{Fixture, Step};
    use std::{path::Path, sync::Arc};

    let _lint = lint::Lint::new();
    let mut package = otalk_package::Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/rex"))?;
    for top in [false, true] {
        if top {
            let source = package.files.get_mut("vault.otalk").unwrap();
            *source = std::str::from_utf8(source)?.replace(r#"position: "bottom""#, r#"position: "top""#).into_bytes();
        }
        let program = Arc::new(package.effective(&[])?.compile(&[])?);
        for activity in [false, true] {
            let program = program.clone();
            let fixture = Fixture { width: 780., height: 420., ..Default::default() };
            let steps = if activity { vec![Step::Command { key: "workspace".into(), action: "change".into(), args: vec!["activity".into()] }] } else { Vec::new() };
            let mut desktop = Desktop::cancellable("olo.otalk.preview", "Rex", move |stop| otalk_check::interactive_example(program.clone(), &fixture, &steps, &[], stop)).size(780., 420.).preview();
            desktop.isolate_preview();
            let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
            hub.open(None);
            let window = &hub.windows[&1];
            lint::until_drawn(window, "the workspace sidebar", |w, _| w.component_node("nav-vault").is_some());
            let check = |narrow: bool| {
                let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
                let find = |role: &str, name: &str| nodes.iter().find(|n| !n.offscreen && n.role == role && n.name.as_deref() == Some(name));
                let workspace = find("Image", "Workspace").unwrap();
                let link = find("Button", tr("Secrets Vault")).unwrap();
                let add = find("Button", tr("Add Host…"));
                let sessions = find("Label", "Sessions").unwrap();
                let list = find("Label", "Activity").unwrap();
                assert!(workspace.x >= m::SPACING);
                assert!(!link.enabled && !link.clickable);
                assert!(sessions.y + sessions.height <= list.y);
                assert_eq!(add.is_some(), !activity);
                if top {
                    assert!(link.y + link.height <= sessions.y);
                } else {
                    assert!(list.y + list.height <= link.y);
                    assert!((workspace.y + workspace.height - link.y - link.height - 1.).abs() <= 0.5);
                }
                if let Some(add) = add {
                    assert!(!add.enabled && !add.clickable);
                    assert!(list.y + list.height <= add.y);
                    if !top && narrow {
                        assert!(add.y + add.height + m::TIGHT <= link.y && add.x == link.x);
                    } else {
                        assert!((workspace.y + workspace.height - add.y - add.height - 1.).abs() <= 0.5);
                        if !top {
                            assert!(add.x + add.width + m::SPACING <= link.x && add.y == link.y);
                        }
                    }
                }
            };
            check(false);
            if !top && !activity {
                lint::drawn(window, |cx| cx.resize_window(size(px(360.), px(220. + m::MENU_BAR_HEIGHT))));
                lint::until_drawn(window, "the narrow sidebar", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(360.));
                check(true);
            }
            window.close();
        }
    }
    Ok(())
}

#[test]
fn the_rex_comparison_follows_the_chosen_pane_header_without_activating_it() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, lint, px, size, words::tr};
    use otalk_check::Fixture;
    use otalk_package::{Layer, Package};
    use otalk_tools::PreviewSide;
    use std::{path::Path, sync::Arc};

    let _lint = lint::Lint::new();
    let package = Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/rex"))?;
    let change = Layer::parse(
        r#"// @layer {"id":"short-header","name":"Short header","app":"rex","origin":"local","version":1,"host":[1,1],"base":[5,5]}
// @replace pane-header-actions
view paneButtons() for line rex.panes {
    PaneHeaderAction("pane.close")
    PaneHeaderAction("pane.copy_ref")
}
"#,
    )?;
    for (side, layers) in [(PreviewSide::Before, vec![]), (PreviewSide::After, vec![change])] {
        let program = Arc::new(package.effective(&layers)?.compile(&[])?);
        let fixture = Fixture { width: 980., height: 420., ..Default::default() };
        let mut desktop = Desktop::comparison("olo.otalk.preview", "Rex", move |stop| {
            let (app, _, drafts) = otalk_check::interactive_example_with_effects(program.clone(), &fixture, &[], &[], stop)?;
            Ok((app, drafts))
        })
        .comparison_side(side)
        .size(980., 420.)
        .access(|| panic!("The example requested access"), |_| panic!("The example opened the permission panel"));
        desktop.isolate_preview();
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "the terminal example", |w, _| w.component_node("pane-grid").is_some());
        let stock = ["Zoom", "Float", "Copy Reference", "Split Right", "Split Down", "Close Pane"].map(tr);
        let check = |expected: &[&str]| {
            let nodes = lint::nodes(window);
            let buttons = nodes.iter().filter(|n| !n.offscreen && n.role == "Button" && n.name.as_deref().is_some_and(|s| stock.contains(&s))).collect::<Vec<_>>();
            assert_eq!(buttons.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>(), expected);
            assert!(buttons.iter().all(|n| !n.enabled && !n.clickable));
            assert!(buttons.windows(2).all(|pair| pair[0].x + pair[0].width <= pair[1].x && pair[0].y == pair[1].y));
        };
        match side {
            PreviewSide::Before => check(&stock),
            PreviewSide::After => check(&[tr("Close Pane"), tr("Copy Reference")]),
        }
        lint::drawn(window, |cx| cx.resize_window(size(px(360.), px(220.))));
        lint::until_drawn(window, "the compact terminal", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(360.));
        check(&[tr("Close Pane")]);
        window.close();
    }
    Ok(())
}

#[test]
fn the_vault_comparison_wraps_its_duration_choices_without_opening_the_service() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, agent, lint, metrics as m, px, size, words::tr};
    use otalk_check::{Fixture, Step};
    use std::{path::Path, sync::Arc};

    // Changing the language of this window must not affect a parallel test.
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("OLO_LANGUAGE", "en");
    })
    .is_some()
    {
        return Ok(());
    }
    let _lint = lint::Lint::new();
    let package = otalk_package::Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/rex"))?;
    let program = Arc::new(package.effective(&[])?.compile(&[])?);
    let fixture = Fixture { width: 360., height: 220., ..Default::default() };
    let steps = [Step::Command { key: "workspace".into(), action: "change".into(), args: vec!["vault:open".into()] }];
    let mut desktop = Desktop::cancellable("olo.otalk.preview", "Rex", move |stop| otalk_check::interactive_example(program.clone(), &fixture, &steps, &[], stop))
        .size(360., 220. + m::MENU_BAR_HEIGHT)
        .preview()
        .access(|| panic!("The preview requested access"), |_| panic!("The preview opened the permission panel"));
    desktop.isolate_preview();
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    lint::until_drawn(window, "the example vault", |w, _| w.component_node("vault-lifetime").is_some());
    let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
    let label = |name: &str| {
        let text = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("Missing {name}"));
        assert!(!text.offscreen && !text.clickable && !text.enabled);
        text
    };
    let vault = nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some(tr("Secrets Vault"))).expect("the standalone vault");
    assert!(!nodes.iter().any(|n| n.role == "Button" && [tr("Show Terminal"), tr("Add Host…"), tr("Secrets Vault")].contains(&n.name.as_deref().unwrap_or(""))));
    // All the English names fit across the window, but the live vault folds its tabs at this height.
    let menu = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Tabs"))).unwrap();
    assert_eq!(menu.value.as_deref(), Some(tr("Entries")));
    assert!(!menu.enabled && !menu.clickable && !menu.offscreen);
    assert!(menu.y + menu.height <= label(tr("Search entries")).y);
    assert!(!nodes.iter().any(|n| n.role == "Tab"));
    let buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button" && !n.offscreen).collect();
    let more = buttons.last().expect("overflow menu");
    assert_eq!(buttons[0].name.as_deref(), Some(tr("New Secret…")));
    assert_eq!(more.name.as_deref(), Some(tr("More")));
    assert!(!more.enabled && !more.clickable && more.x + more.width <= vault.x + vault.width);
    assert!(buttons.windows(2).all(|pair| pair[0].x + pair[0].width <= pair[1].x));
    let header = nodes.iter().find(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some(tr("Name"))).unwrap();
    assert!(header.y >= more.y + more.height + m::TIGHT);
    assert_eq!(nodes.iter().filter(|n| n.role == "Cell" && n.name.as_deref() == Some(tr("Name")) && !n.offscreen).count(), 2);
    let first = label("15 minutes");
    let last = label("Always");
    assert!(first.y + first.height <= last.y);
    let dialog = nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some(tr("Share Secrets"))).expect("the sharing dialog");
    assert!(!dialog.clickable && !dialog.offscreen && dialog.y >= vault.y + vault.height + m::TIGHT);
    assert!(vault.x >= m::SPACING && last.y + last.height <= dialog.y + dialog.height);
    assert!(label(tr("Share Secrets")).y == dialog.y && label(tr("Share For")).y <= first.y);
    assert!(label("Custom…").y <= last.y);
    // With room for every button the page commands still belong to their
    // tabs. Access for the selected entries stays on the entry toolbar.
    lint::drawn(window, |cx| cx.resize_window(size(px(1240.), px(530. + m::MENU_BAR_HEIGHT))));
    lint::until_drawn(window, "the full entry toolbar", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(1240.));
    let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
    let search = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(tr("Search entries"))).unwrap();
    let tabs: Vec<_> = nodes.iter().filter(|n| n.role == "Tab" && !n.offscreen).collect();
    let expected = ["Entries", "Access", "Host Sync", "History"].map(tr);
    assert_eq!(tabs.len(), expected.len());
    for (i, tab) in tabs.iter().enumerate() {
        assert_eq!(tab.name.as_deref(), Some(expected[i]));
        assert_eq!(tab.selected, Some(i == 0));
        assert!(!tab.clickable && !tab.enabled && tab.y + tab.height <= search.y);
    }
    assert!(tabs.windows(2).all(|pair| pair[0].x < pair[1].x));
    let button = |title: &str| nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(title) && !n.offscreen);
    assert!(button(tr("Access…")) && button(tr("Review Access…")) && button(tr("More")));
    assert!(!button(tr("History")) && !button(tr("Host Sync")) && !button(tr("Sync Now")));

    // Shrinking only the height must switch to the menu too.
    lint::drawn(window, |cx| cx.resize_window(size(px(1240.), px(220. + m::MENU_BAR_HEIGHT))));
    lint::until_drawn(window, "the short vault", |_, cx| !cx.resize_pending() && cx.viewport_size().height == px(220. + m::MENU_BAR_HEIGHT));
    let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Tabs")) && !n.offscreen));
    assert!(!nodes.iter().any(|n| n.role == "Tab"));

    // Even in a tall window, the French titles need the menu at this width.
    assert!(olo_kit::words::set("fr"));
    olo_kit::refresh_all_windows();
    lint::drawn(window, |cx| cx.resize_window(size(px(360.), px(530. + m::MENU_BAR_HEIGHT))));
    lint::until_drawn(window, "the compact vault", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(360.));
    let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
    let menu = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Tabs"))).unwrap();
    assert_eq!(menu.value.as_deref(), Some(tr("Entries")));
    assert!(!menu.enabled && !menu.clickable && !menu.offscreen);
    assert!(!nodes.iter().any(|n| n.role == "Tab"));
    assert_eq!(nodes.iter().filter(|n| n.role == "Cell" && n.name.as_deref() == Some(tr("Name")) && !n.offscreen).count(), 2);
    let dialog = nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some(tr("Share Secrets"))).unwrap();
    let vault = nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some(tr("Secrets Vault"))).unwrap();
    let forever = olo_kit::words::tr_keyed("No expiration", "Always");
    let last = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(forever) && !n.offscreen).unwrap();
    assert!(dialog.y >= vault.y + vault.height + m::TIGHT && last.y + last.height <= dialog.y + dialog.height);
    lint::drawn(window, |cx| cx.resize_window(size(px(530.), px(530. + m::MENU_BAR_HEIGHT))));
    lint::until_drawn(window, "the wide vault", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(530.));
    let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.role == "Tab" && n.name.as_deref() == Some(tr("Host Sync")) && !n.offscreen));
    window.close();
    Ok(())
}

#[test]
fn a_personal_vault_keeps_the_requested_order_when_switching_pages() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{
        Proxy, View as _, agent, lint,
        words::{count, tr},
    };
    use otalk_lang::{Inputs, compile};
    use std::sync::Arc;

    let _lint = lint::Lint::new();
    let app = r#"app Notebook {
    title "Notebook"
    icon "key"
    state above = true
    view {
        Panel {
            Toolbar { Button("Switch layout", id:"switch", press:()=>above = !above) }
            VaultModel(id:"private", grow:1) {
                if above {
                    VaultStatus(id:"top")
                    VaultTools { VaultAction("new"); VaultAction("invert"); VaultAction("history") }
                    VaultEntries()
                    VaultSearch()
                } else {
                    VaultSearch()
                    VaultEntries()
                    VaultTools { VaultAction("history"); VaultAction("invert"); VaultAction("new"); VaultAction("select-all"); VaultAction("select-none") }
                    VaultStatus(id:"bottom")
                }
            }
        }
    }
}"#;
    let program = Arc::new(compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let mut desktop = Desktop::new("olo.otalk-example", "Notebook", move || Ok(otalk_runtime::Runtime::new(program.clone())?)).size(760., 360.).preview();
    desktop.isolate_preview();
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    for (index, key) in ["top", "bottom", "top"].into_iter().enumerate() {
        if index != 0 {
            lint::drawn(window, |cx| {
                assert!(cx.update_main_view(|w: &mut super::Window, cx| w.command("otalk:switch", cx)).unwrap());
            });
        }
        lint::until_drawn(window, "the new vault layout", move |w, _| w.component_node(key).is_some());
        let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
        let find = |role: &str, label: &str| nodes.iter().find(|n| !n.offscreen && n.role == role && n.name.as_deref() == Some(label)).unwrap_or_else(|| panic!("Missing {label} in {nodes:?}"));
        assert!(!nodes.iter().any(|n| n.role == "Tab" || n.role == "Image" && n.name.as_deref() == Some(tr("Share Secrets"))));
        let search = find("Label", tr("Search"));
        let entries = find("ColumnHeader", tr("Name"));
        let new = find("Button", tr("New Secret…"));
        let history = find("Button", tr("History"));
        let invert = find("Button", tr("Invert Selection"));
        let status = find("Label", &count(2, "{n} entry", "{n} entries"));
        let review = find("Button", tr("Review Access…"));
        let expected = if key == "top" {
            // The commands fit. Select All and Select None are in More.
            let more = find("Button", tr("More"));
            assert!(new.x < invert.x && invert.x < history.x && history.x < review.x && review.x < more.x);
            [status, new, entries, search]
        } else {
            let all = find("Button", tr("Select All"));
            let none = find("Button", tr("Select None"));
            assert!(history.x < invert.x && invert.x < new.x && new.x < all.x && all.x < none.x && none.x < review.x);
            assert!(!nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(tr("More"))));
            [search, entries, new, status]
        };
        assert!(expected.windows(2).all(|pair| pair[0].y + pair[0].height <= pair[1].y), "{key} {nodes:?}");
        assert!(!new.enabled && !history.clickable && !search.clickable);
    }
    window.close();
    Ok(())
}

#[test]
fn the_remote_desktop_preview_shows_the_chosen_sign_in_options_without_live_inputs() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{
        Proxy, agent, lint, metrics as m,
        words::{label_name, tr},
    };
    use otalk_check::{Fixture, Step};
    use std::{path::Path, sync::Arc};

    let _lint = lint::Lint::new();
    let package = otalk_package::Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/rdp"))?;
    let program = Arc::new(package.effective(&[])?.compile(&[])?);
    for (width, height, viewer, tips) in [(780., 520., false, true), (780., 520., true, false), (360., 260., true, true)] {
        let program = program.clone();
        let fixture = Fixture { width: f64::from(width), height: f64::from(height), ..Default::default() };
        let mut steps = vec![];
        if viewer {
            steps.push(Step::Click { key: "view-only".into() });
        }
        if !tips {
            steps.push(Step::Click { key: "show-tips".into() });
        }
        let mut desktop = Desktop::cancellable("olo.otalk.preview", "Remote Desktop", move |stop| otalk_check::interactive_example(program.clone(), &fixture, &steps, &[], stop))
            .size(width, height + m::MENU_BAR_HEIGHT)
            .preview()
            .access(|| panic!("The preview requested access"), |_| panic!("The preview opened the permission panel"));
        desktop.isolate_preview();
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "the sign-in example", |w, _| w.component_node("sign-in").is_some());
        let nodes = lint::drawn(window, |cx| agent::tree(cx).nodes);
        let find = |role: &str, name: &str| nodes.iter().find(|n| !n.offscreen && n.role == role && n.name.as_deref() == Some(name));
        let inputs = [("TextInput", "Computer:"), ("TextInput", "Username:"), ("PasswordInput", "Password:")].map(|(role, label)| find(role, label_name(tr(label))).expect("empty field"));
        let connect = find("Button", tr(if viewer { "Connect to View" } else { "Connect" })).expect("disabled connection command");
        let choice = find("Button", tr(olo_remote_display::SignInLayout::SAVED));
        if width >= 780. {
            assert!(choice.is_some(), "the form should show the saved login option");
        }
        if let Some(button) = choice {
            assert!(inputs[2].y + inputs[2].height < button.y);
            assert!(button.x + button.width < connect.x || button.y + button.height < connect.y);
        }
        for part in inputs.into_iter().chain([connect]).chain(choice) {
            assert!(!part.enabled && !part.clickable && !part.focused && part.value.is_none(), "{part:?}");
        }
        assert!(inputs.windows(2).all(|pair| pair[0].x == pair[1].x && pair[0].y + pair[0].height < pair[1].y));
        assert!(inputs[2].y + inputs[2].height < connect.y);
        assert_eq!(find("Label", tr("Remote Desktop")).is_some(), height >= 360.);
        assert_eq!(find("Label", tr("Use the account and Remote Desktop password on the other computer.")).is_some(), tips && height >= 360.);
        window.close();
    }
    Ok(())
}

#[test]
fn activity_comparison_shows_the_notebooks_own_readings_for_each_page() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{MouseButton, Proxy, lint, point, px, style, words::tr};
    use std::{path::Path, sync::Arc};

    let _lint = lint::Lint::new();
    let package = otalk_package::Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/activity"))?;
    let program = Arc::new(package.effective(&[])?.compile(&[])?);
    let mut desktop = Desktop::comparison("olo.otalk.preview", "Activity", move |stop| {
        let (app, _, drafts) = otalk_check::interactive_example_with_effects(program.clone(), &Default::default(), &[], &[], stop)?;
        Ok((app, drafts))
    })
    .size(900., 620.);
    desktop.isolate_preview();
    let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
    hub.open(None);
    let window = &hub.windows[&1];
    lint::until_drawn(window, "the Activity sidebar", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "ListItem" && n.clickable));

    let check = |page: &'static str, names: &[&str], expected: &[(&str, String)]| {
        let target = lint::nodes(window).into_iter().find(|n| n.role == "ListItem" && n.name.as_deref() == Some(tr(page)) && !n.offscreen).unwrap();
        let at = point(px(target.x + target.width / 2.), px(target.y + target.height / 2.));
        for down in [true, false] {
            lint::drawn(window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        lint::until_drawn(window, page, move |_, cx| cx.agent_nodes().iter().any(|n| n.role == "ListItem" && n.selected == Some(true) && n.name.as_ref().is_some_and(|s| s.as_str() == tr(page))));
        let nodes = lint::nodes(window);
        let readings = nodes.iter().filter(|n| !n.offscreen && matches!(n.role.as_str(), "Heading" | "Status" | "Graph")).collect::<Vec<_>>();
        for name in names {
            assert_eq!(readings.iter().filter(|n| n.name.as_deref() == Some(*name)).count(), 1, "{page} should show {name} once, {readings:?}");
        }
        for (name, value) in expected {
            assert!(readings.iter().any(|n| n.name.as_deref() == Some(*name) && n.value.as_deref() == Some(value.as_str())), "Missing {name} in {page}, {readings:?}");
        }
        assert!(readings.iter().all(|n| !n.enabled && !n.clickable));
        assert!(!nodes.iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some(tr("Processes"))), "{page} showed the whole process list");
    };
    check("Supervisor", &[tr("Supervisor"), tr("Finding"), tr("Lowered")], &[(tr("Finding"), tr("Nothing found").into())]);
    check("CPU", &[tr("CPU"), tr("Cores"), "CPU 1", "CPU 4"], &[("CPU 4", style::percent(48., 1))]);
    check("Memory", &[tr("Memory Pressure"), "MemAvailable"], &[("MemTotal", olo_kit::files::format_size(8_u64 << 30))]);
    check("Disks", &[tr("Disks"), tr("Volumes")], &[(tr("Free"), olo_kit::files::format_size(221_000_000_000))]);
    check("Network", &[tr("Network"), tr("Connections"), "Atlas (103)"], &[(tr("Program"), "Atlas".into())]);
    check("GPU", &[tr("GPU"), tr("Memory on the GPU"), "Map Studio (101)"], &[]);
    check("Displays", &["DP-1", "eDP-1", "DP-2"], &[(tr("Capture debug information"), tr("Off").into())]);
    check("Inputs", &[tr("Pointer"), tr("Touchpad"), tr("What You Did")], &[(tr("Clicks"), style::integer(42_u32)), (tr("Keys"), style::integer(310_u32))]);
    check("AI", &[tr("Command Suggestions"), tr("Latency"), tr("Learning")], &[(tr("Latency"), olo_kit::tr!("{} µs", 2)), (tr("Taken"), style::integer(4_311_u64))]);
    check("Sensors", &[tr("Battery"), tr("Temperature")], &[(tr("Fans"), tr("Unavailable").into())]);
    check("System", &[tr("This Computer")], &[(tr("Kernel"), "Linux".into())]);
    check("Graphs", &[], &[]);
    let nodes = lint::nodes(window);
    let charts: Vec<_> = nodes.iter().filter(|n| n.role == "Graph" && !n.offscreen).collect();
    assert_eq!(charts.len(), 2);
    for (chart, keys) in charts.iter().zip([&["cpu", "memory", "cached"][..], &["net-rx", "net-tx", "disk-read", "disk-write"]]) {
        let readings: Vec<_> = keys.iter().map(|key| olo_activity::example_series(key).unwrap()).collect();
        let summary = readings.iter().map(|s| format!("{}: {}", tr(s.name), s.format(s.values[60]))).collect::<Vec<_>>().join(", ");
        let legend = readings.iter().map(|s| format!("{} {}", tr(s.name), s.format(s.values[60]))).collect::<Vec<_>>().join(" · ");
        assert_eq!(chart.value.as_deref(), Some(summary.as_str()));
        assert!(nodes.iter().any(|n| n.role == "Label" && !n.offscreen && n.name.as_deref() == Some(legend.as_str())), "missing {legend}");
    }
    check("CPU", &[tr("CPU"), tr("Cores")], &[]);
    lint::drawn(window, |cx| cx.resize_window(olo_kit::size(px(360.), px(220.))));
    lint::until_drawn(window, "the narrow section menu", |_, cx| !cx.resize_pending() && cx.agent_nodes().iter().any(|n| n.role == "ComboBox"));
    let compact = lint::nodes(window);
    for name in ["CPU", "Cores", "Load"] {
        assert!(compact.iter().any(|n| !n.offscreen && matches!(n.role.as_str(), "Graph" | "Heading") && n.name.as_deref() == Some(tr(name))), "{name} in {compact:?}");
    }
    window.close();
    Ok(())
}

#[test]
fn activity_comparison_distinguishes_the_cpu_page_from_a_three_line_graph() -> anyhow::Result<()> {
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, lint, metrics as m, px, style, words::tr};
    use otalk_check::{Fixture, Step};
    use otalk_package::{Layer, Package};
    use otalk_tools::PreviewSide;
    use std::{path::Path, sync::Arc};

    let _lint = lint::Lint::new();
    let package = Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/activity"))?;
    // Keep the four cards below the graph. A graph on its own always had
    // room to show its legend, even when the two complete pages did not.
    let change = Layer::parse(
        r#"// @layer {"id":"cpu-detail","name":"CPU detail","app":"activity","origin":"local","version":1,"host":[1,1],"base":[3,3]}
// @replace activity-cpu
view cpuPage(perCore: Bool) for lines activity.monitor, activity.layout {
    ResourceGraph(["cpu", "cpu-system", "cpu-iowait"], legend: true, height: 160, id: "cpu-detail")
    if perCore { ProcessorCores(id: "core-load") }
    ProcessorSpeeds()
    IdleStates()
    SystemLoad()
}
"#,
    )?;
    for (side, layers) in [(PreviewSide::Before, vec![]), (PreviewSide::After, vec![change])] {
        let program = Arc::new(package.effective(&layers)?.compile(&[])?);
        let fixture = Fixture { width: 760., height: 440., ..Default::default() };
        let steps = [Step::Command { key: "browser".into(), action: "change".into(), args: vec!["CPU".into()] }];
        let mut desktop = Desktop::comparison("olo.otalk.preview", "Activity", move |stop| {
            let (app, _, drafts) = otalk_check::interactive_example_with_effects(program.clone(), &fixture, &steps, &[], stop)?;
            Ok((app, drafts))
        })
        .comparison_side(side)
        .size(760., 440. + olo_kit::menu::BAR_HEIGHT);
        desktop.isolate_preview();
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "the CPU page", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Graph" && n.name.as_ref().map(|s| s.as_str()) == Some(tr("CPU"))));
        let nodes = lint::nodes(window);
        let visible = |role: &str, name: &str| nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name) && !n.offscreen);
        let readings: &[(&'static str, f64)] = match side {
            PreviewSide::Before => &[("Busy", 38.), ("User", 30.), ("System", 8.), ("I/O wait", 2.)],
            PreviewSide::After => &[("CPU", 38.), ("System", 8.), ("I/O wait", 2.)],
        };
        let expected = readings.iter().map(|&(name, value)| format!("{} {}", tr(name), style::percent(value, 1))).collect::<Vec<_>>().join(" · ");
        let legend = visible("Label", &expected).unwrap_or_else(|| panic!("{side:?} should show {expected}"));
        let graph = visible("Graph", tr("CPU")).unwrap();
        assert!(legend.y >= graph.y + 2. * m::LIST_ROW && legend.y + legend.height <= graph.y + graph.height + 1.);
        assert!(legend.height <= m::LIST_ROW && !legend.clickable && !legend.enabled);
        for name in ["CPU 1", "CPU 2", "CPU 3", "CPU 4", tr("Page faults")] {
            assert!(visible("Status", name).is_some(), "{side:?} lost {name}");
        }
        lint::drawn(window, |cx| cx.resize_window(olo_kit::size(px(360.), px(220.))));
        lint::until_drawn(window, "the narrow section menu", |_, cx| !cx.resize_pending() && cx.agent_nodes().iter().any(|n| n.role == "ComboBox"));
        let compact = lint::nodes(window);
        assert!(compact.iter().any(|n| n.role == "Graph" && n.height >= m::LIST_ROW + m::TIGHT && !n.offscreen));
        for name in ["Cores", "Load"] {
            assert!(compact.iter().any(|n| n.role == "Heading" && n.name.as_deref() == Some(tr(name)) && !n.offscreen));
        }
        window.close();
    }
    Ok(())
}

#[test]
fn activity_preview_keeps_each_line_color_when_readings_move() {
    use olo_activity::ExampleSeries;
    use olo_kit::palette::{Palette, ThemeMode, looks};

    // CPU used to take the fifth palette entry, the same pink as GPU.
    let keys = ["gpu-busy", "cpu-system", "cpu-user", "cpu-iowait", "cpu"];
    let traffic = ["net-rx", "net-tx", "disk-read", "disk-write"];
    for p in [Palette::light(), Palette::dark(), looks::palette("oceanic-next", ThemeMode::Light)] {
        for keys in [&keys[..], &traffic[..]] {
            let original = ExampleSeries::lines(&p, keys);
            let reordered = ExampleSeries::lines(&p, &keys.iter().copied().rev().collect::<Vec<_>>());
            assert_eq!(original.len(), keys.len());
            for (i, &(series, ink)) in original.iter().enumerate() {
                assert_eq!(series.key, keys[i]);
                assert_eq!(ink, reordered[keys.len() - 1 - i].1);
                assert!(original[..i].iter().all(|(_, used)| *used != ink), "duplicate color for {}", series.key);
            }
        }
    }
}
