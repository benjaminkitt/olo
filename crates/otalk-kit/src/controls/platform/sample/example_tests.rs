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
