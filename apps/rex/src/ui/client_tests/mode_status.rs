//! Mode labels share the workspace chrome without covering commands or resizing the shell.
use super::*;

fn mode(desk: &Desk, name: Option<&'static str>) {
    drawn(&desk.window, move |cx| {
        if let Some(name) = name {
            app().keymap.enter_mode(name.into(), false);
        } else {
            app().keymap.exit_all_modes();
        }
        cx.update_main_view(|_: &mut RexWindow, cx| cx.invalidate()).unwrap();
    });
}

fn nodes(desk: &Desk) -> Vec<agent::Node> {
    drawn(&desk.window, |cx| cx.agent_nodes())
}

fn rect(nodes: &[agent::Node], role: &str, contains: &str) -> Bounds<Pixels> {
    let mut matches = nodes.iter().filter(|n| n.role == role && (contains.is_empty() || n.name.as_ref().is_some_and(|name| name.contains(contains))));
    let node = matches.next().unwrap_or_else(|| panic!("Missing {role} {contains:?} in {nodes:?}"));
    assert!(matches.next().is_none(), "Duplicate {role} {contains:?}");
    assert!(node.bounds.size.width > px(0.) && node.bounds.size.height > px(0.));
    node.bounds
}

fn status_row(desk: Desk) {
    desk.hub.state.lock().unwrap().settings.sidebar_mode = SidebarMode::Sessions;
    select_copy_test_pane(&desk);
    drawn(&desk.window, |cx| {
        cx.update_main_view(|w: &mut RexWindow, cx| {
            w.side_pane.set_collapsed(false);
            w.presentation.status_parts = Some(status_parts::StatusParts::new([("grid".into(), String::new(), true)]).unwrap());
            cx.invalidate();
        })
        .unwrap();
    });
    let before = nodes(&desk);
    let shell = rect(&before, "Terminal", "");
    let add = rect(&before, "Button", olo_kit::words::tr("Add Host…"));
    mode(&desk, Some("inner"));
    let on = nodes(&desk);
    let badge = rect(&on, "Status", "MODE: INNER");
    let grid = rect(&on, "Label", " × ");
    assert_eq!(shell, rect(&on, "Terminal", ""));
    assert_eq!(add, rect(&on, "Button", olo_kit::words::tr("Add Host…")));
    assert!(badge.top() >= add.bottom() && badge.top() >= shell.bottom());
    assert!(badge.top() <= grid.center().y && grid.center().y <= badge.bottom() && badge.right() <= grid.left());

    desk.run("pane.copy_mode.enter");
    let copy = nodes(&desk);
    let key = rect(&copy, "Status", "MODE: INNER");
    let text = rect(&copy, "Status", "COPY");
    assert!(!key.intersects(&text));
    assert!(text.top() >= add.bottom() && text.right() <= rect(&copy, "Label", " × ").left());
    assert_eq!(shell, rect(&copy, "Terminal", ""));
    desk.run("pane.copy_mode.exit");
    mode(&desk, None);
    let off = nodes(&desk);
    assert_eq!(shell, rect(&off, "Terminal", ""));
    assert_eq!(rect(&before, "Label", " × ").left(), rect(&off, "Label", " × ").left());
    assert!(!off.iter().any(|n| n.role == "Status" && n.name.as_ref().is_some_and(|s| s.starts_with("MODE: ") || s.starts_with("COPY"))));
}

#[test]
fn hosted_modes_fit_beside_the_grid_and_clear_add_host() {
    let Some(desk) = Desk::open_otalk("mode_status::hosted_modes_fit_beside_the_grid_and_clear_add_host") else { return };
    status_row(desk);
}

#[test]
fn standalone_modes_fit_beside_the_grid_and_clear_add_host() {
    let Some(desk) = Desk::open("mode_status::standalone_modes_fit_beside_the_grid_and_clear_add_host") else { return };
    status_row(desk);
}

#[test]
fn hidden_status_keeps_the_terminal_size_and_all_tab_targets() {
    use pane_controls::{PaneControl, WorkspaceArea};
    let Some(desk) = Desk::open_otalk("mode_status::hidden_status_keeps_the_terminal_size_and_all_tab_targets") else { return };
    select_copy_test_pane(&desk);
    for position in ["above", "below", "right", "left", ""] {
        let mut rows = vec![PaneControl::Breadcrumbs, PaneControl::FindBar, PaneControl::PaneGrid { actions: vec![], empty: String::new(), corner: String::new(), taskbar: vec![] }];
        if !position.is_empty() {
            rows.insert(0, PaneControl::TabStrip { new_tab: true, child_tabs: true, icons: false, orientation: position.into() });
        }
        drawn(&desk.window, move |cx| {
            cx.update_main_view(|w: &mut RexWindow, cx| {
                w.side_pane.set_collapsed(false);
                w.presentation.panes = WorkspaceArea::new(rows).unwrap();
                w.presentation.status_parts = None;
                cx.invalidate();
            })
            .unwrap();
        });
        let before = nodes(&desk);
        let shell = rect(&before, "Terminal", "");
        let tabs = |nodes: &[agent::Node]| nodes.iter().filter(|n| n.role == "Tab" && n.selected.is_some()).map(|n| n.name.clone()).collect::<Vec<_>>();
        assert_eq!(tabs(&before).is_empty(), position.is_empty(), "{position}");
        mode(&desk, Some("inner"));
        let on = nodes(&desk);
        let badge = rect(&on, "Status", "MODE: INNER");
        assert_eq!(shell, rect(&on, "Terminal", ""), "{position}");
        assert_eq!(tabs(&on), tabs(&before), "{position}");
        assert!(on.iter().filter(|n| matches!(n.role, "Button" | "Tab")).all(|n| !n.bounds.intersects(&badge)), "{position}");
        assert_eq!(shell.intersects(&badge), position.is_empty(), "{position}");
        mode(&desk, None);
        assert_eq!(shell, rect(&nodes(&desk), "Terminal", ""));
    }
}

#[test]
fn the_focused_heading_takes_the_mode_when_the_bars_are_hidden() {
    use pane_controls::{PaneControl, WorkspaceArea};
    let Some(desk) = Desk::open_otalk("mode_status::the_focused_heading_takes_the_mode_when_the_bars_are_hidden") else { return };
    select_copy_test_pane(&desk);
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.settings.pane_header_behavior = BarBehavior::Always;
        let host = state.hosts.get_mut("work").unwrap();
        let tab = &mut host.sessions.get_mut("S").unwrap().windows[0];
        tab.layers[0] = serde_json::from_value(json!({
            "kind":"tiled","layer_id":"L","blocks":[{"block_id":"B"},{"block_id":"notes"}],
            "layout":{"split":{"split_id":"pair","direction":"horizontal","ratio":0.5,"before":{"block_id":"B"},"after":{"block_id":"notes"}}}
        }))
        .unwrap();
        let key = BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: "notes".into() };
        let mut notes = crate::hub::BlockRuntime::new(40, 10, &TerminalTheme::default());
        notes.title = "Notes".into();
        state.blocks.insert(key, Arc::new(Mutex::new(notes)));
    }
    drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.side_pane.set_collapsed(true);
            v.presentation.status_parts = None;
            v.presentation.panes = WorkspaceArea::new(vec![
                PaneControl::Breadcrumbs,
                PaneControl::FindBar,
                PaneControl::PaneGrid { actions: vec!["pane.close".into()], empty: String::new(), corner: String::new(), taskbar: vec![] },
            ])
            .unwrap();
            v.redraw_panes(cx);
        })
        .unwrap();
    });
    mode(&desk, Some("inner"));
    for (id, index) in [("B", 0), ("notes", 1), ("B", 0)] {
        {
            let mut state = desk.hub.state.lock().unwrap();
            let host = state.hosts.get_mut("work").unwrap();
            host.sessions.get_mut("S").unwrap().windows[0].focused_block_id = Some(id.into());
        }
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.redraw_panes(cx)).unwrap());
        let on = nodes(&desk);
        let mut terminals = on.iter().filter(|n| n.role == "Terminal").map(|n| n.bounds).collect::<Vec<_>>();
        assert_eq!(terminals.len(), 2);
        terminals.sort_by(|a, b| f32::from(a.left()).total_cmp(&f32::from(b.left())));
        let badge = rect(&on, "Status", "MODE: INNER");
        let pane = terminals[index];
        assert!(badge.bottom() <= pane.top() && badge.left() >= pane.left() && badge.right() <= pane.right(), "{id}: {badge:?}, {pane:?}");
        assert!(on.iter().filter(|n| n.role == "Button").all(|n| !n.bounds.intersects(&badge)));
    }
}
