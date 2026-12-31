use super::*;

fn page(id: &str, title: &str) -> CommandPage {
    CommandPage { id: id.into(), title: title.into(), ..Default::default() }
}

fn browser() -> CommandBrowser {
    let mut workspace = page("work", "Workspace");
    workspace.children.push(page("nested", "Tabs"));
    workspace.keywords.push("navigation".into());
    CommandBrowser {
        categories: vec![("All Commands".into(), "all".into())],
        pages: vec![workspace, page("files", "Files")],
        tools: [("Save", "save"), ("Edit Shortcut…", "edit"), ("Run", "run")].into_iter().map(|(name, tool)| (name.into(), tool.into())).collect(),
        ..Default::default()
    }
    .clean()
}

fn row(action: &str, label: &str) -> Row {
    Row { action: action.into(), title: label.into(), sequence: String::new(), args: None, source: "Studio".into(), forwarded: false, server: false }
}

#[test]
fn duplicate_or_missing_page_ids_and_excessive_depth_are_rejected() {
    let mut config = browser();
    config.validate_pages().unwrap();
    config.pages[1].id.clear();
    assert!(config.validate_pages().is_err());
    config.pages[1].id = "nested".into();
    assert!(config.validate_pages().is_err());
    config.pages.clear();
    for depth in 1..=7 {
        let children = std::mem::take(&mut config.pages);
        config.pages.push(CommandPage { children, ..page(&depth.to_string(), "Layer") });
        assert_eq!(config.validate_pages().is_ok(), depth <= 6);
    }
}

#[test]
fn each_page_lists_only_real_commands_in_the_requested_order() {
    let config = browser();
    let mut recent = page("recent", "Common");
    recent.commands = vec![("Move focus".into(), "session.switch".into()), ("Missing".into(), "missing.action".into())];
    recent.groups.push("View".into());
    let rows = [row("app.toggle_sidebar", "Toggle Sidebar"), row("session.switch", "Switch Session"), row("session.close", "Close Session")];
    let visible = |query| matches(&config, Some(&recent), &rows, &KeymapLayer::default(), query).actions;
    assert_eq!(visible(""), [1, 0]);
    assert_eq!(visible("move studio"), [1]);
    assert!(visible("drawer tgsl").is_empty());
    assert_eq!(visible("drawer tgsb"), [0]);
    assert!(visible("missing.action").is_empty());
}

#[test]
fn a_command_named_in_full_beats_a_page_keyword_but_keeps_the_page_accessible() {
    let mut config = browser();
    // Pasting a translated menu title should still select the command
    // when a page also matches every word, including the ellipsis.
    let translated = [row("session.switch", "Sitzung wechseln …")];
    config.pages[0].keywords.push("Sitzung wechseln oder schließen …".into());
    let pasted = "sitzung wechseln …";
    let found = matches(&config, None, &translated, &KeymapLayer::default(), pasted);
    assert_eq!(found.named_command(&config.pages, &translated, pasted, 0), Some(1));

    config.pages[0].keywords.extend(["switch".into(), "sessions".into()]);
    let mut rows = [row("session.switch", "Switch Sessions…")];
    let matches = matches(&config, None, &rows, &KeymapLayer::default(), "switch sessions");
    assert_eq!(matches.links, [0]);
    assert_eq!(matches.actions, [0]);
    let select = |rows: &[Row], pages: &[CommandPage], query, live| matches.named_command(pages, rows, query, live);
    assert_eq!(select(&rows, &config.pages, "switch sessions", 0), Some(1));
    assert_eq!(select(&rows, &config.pages, "switch sessions…", 0), Some(1));
    assert_eq!(select(&rows, &config.pages, "switch", 0), None);
    assert_eq!(select(&rows, &config.pages, "switch sessions", 1), None);
    rows[0].server = true;
    assert_eq!(select(&rows, &config.pages, "switch sessions", 0), None);
    rows[0].server = false;
    config.pages[0].title = "Switch Sessions".into();
    assert_eq!(select(&rows, &config.pages, "switch sessions", 0), None);
}

#[test]
fn exact_ids_win_over_keyword_matches_and_titles_can_be_localized() {
    let mut config = browser();
    config.pages[1].keywords.push("client.sidebar.toggle".into());
    let rows = [row("app.toggle_sidebar", "Show Sidebar")];
    let results = matches(&config, None, &rows, &KeymapLayer::default(), "client.sidebar.toggle");
    assert!(results.links.is_empty());
    assert_eq!(results.actions, [0]);
    let results = matches(&config, None, &rows, &KeymapLayer::default(), "nav wsp");
    assert_eq!(results.links, [0]);
    config.pages[1].title = "Файлы".into();
    let results = matches(&config, None, &rows, &KeymapLayer::default(), "фйл");
    assert_eq!(results.links, [1]);
}

#[test]
fn returning_follows_the_exact_binding_and_restores_its_place_on_screen() {
    let config = browser();
    let mut nav = History::default();
    nav.path.push("work".into());
    nav.links.push(0);
    let mut rows = vec![row("session.switch", "Switch"), row("pane.move", "Move"), row("pane.move", "Move")];
    rows[1].args = Some(serde_json::json!({"direction":"left"}));
    rows[2].args = Some(serde_json::json!({"direction":"right"}));
    let position = Position { query: "move".into(), item: nav.mark(&config, &rows, &[0, 1, 2], 3), index: Some(3), offset: -2. * m::LIST_ROW };
    nav.saved.insert("work".into(), position);
    nav.path.push("nested".into());
    assert_eq!(nav.page(&config).unwrap().title, "Tabs");
    nav.path.pop();
    let old = &nav.saved[nav.current()];
    assert_eq!(old.query, "move");
    assert_eq!(nav.restore(&config, &rows, &[1, 2, 0], old), (Some(2), -m::LIST_ROW));
    assert_eq!(nav.restore(&config, &rows, &[1, 0], old).0, None);
}

#[test]
fn moving_or_removing_a_page_never_redirects_a_saved_selection() {
    let mut config = browser();
    let mut nav = History { links: vec![0, 1], ..Default::default() };
    let position = Position { item: nav.mark(&config, &[], &[], 0), query: String::new(), index: Some(0), offset: 0. };
    config.pages.reverse();
    config.pages[1].title = "Navigation".into();
    assert_eq!(nav.restore(&config, &[], &[], &position).0, Some(1));
    nav.path = vec!["work".into(), "nested".into()];
    let child = config.pages[1].children.pop().unwrap();
    config.pages[0].children.push(child);
    nav.reconcile(&config);
    assert_eq!(nav.current(), "work");
    config.pages.pop();
    nav.reconcile(&config);
    assert_eq!(nav.current(), "");
    assert_eq!(nav.restore(&config, &[], &[], &position).0, None);
}

#[test]
fn palette_and_editor_tools_stay_separate_and_movements_stop_at_the_edges() {
    let config = browser();
    let buttons = |kind: Browser| kind.tools(&config).map(|(tool, _)| tool).collect::<Vec<_>>();
    assert_eq!(buttons(Browser::Shortcuts), [Tool::Save, Tool::Run]);
    assert_eq!(buttons(Browser::Palette(ui::WinId(4))), [Tool::Edit, Tool::Run]);
    assert_eq!(move_to("home", Some(6), 13, 4), Some(0));
    assert_eq!(move_to("end", None, 13, 4), Some(12));
    assert_eq!(move_to("pageup", Some(7), 13, 4), Some(3));
    assert_eq!(move_to("pageup", Some(3), 13, 4), Some(0));
    assert_eq!(move_to("pagedown", Some(8), 13, 20), Some(12));
    assert_eq!(move_to("pagedown", Some(8), 13, 0), Some(9));
    assert_eq!(move_to("pagedown", Some(0), 0, 1), None);
}
