use super::*;
use olo_rex_client::{KeymapAction, KeymapMode};
use serde_json::json;

fn layer() -> KeymapLayer {
    KeymapLayer { name: "olo-user".into(), ..Default::default() }
}

fn engine() -> KeymapEngine {
    let mut engine = KeymapEngine::default();
    let binding = |key: &str, action: &str| KeymapBinding { keys: vec![key.into()], action: action.into(), source: Some("init.lua".into()), ..Default::default() };
    engine.rebuild_with_actions(
        &[binding("cmd+/", "app.toggle_sidebar"), binding("ctrl+b>s", "layout")],
        &[KeymapMode { name: "resize".into(), ..Default::default() }],
        &[],
        &[
            KeymapAction { name: "layout".into(), title: Some("Workspace".into()), kind: Some("lua".into()), ..Default::default() },
            KeymapAction { name: "internal".into(), kind: Some("lua".into()), title: Some("Hidden".into()), no_palette: true, ..Default::default() },
        ],
    );
    engine
}

#[test]
fn a_new_shortcut_reports_a_prefix_conflict_and_keeps_the_other_command() {
    let engine = engine();
    let rows = rows(&engine, &layer());
    assert!(rows.iter().any(|row| row.title == "Workspace" && row.sequence == "ctrl+b>s" && row.source == "init.lua"));
    assert!(!rows.iter().any(|row| row.action == "internal"));
    let old = rows.iter().find(|row| row.action == "app.toggle_sidebar").unwrap();
    let change = propose(&engine, layer(), old, Edit::Save, "control+b", "").unwrap();
    assert_eq!(change.conflict.as_deref(), Some("layout"));
    assert_eq!(change.layer.removals.len(), 1);
    let removal = &change.layer.removals[0];
    assert_eq!(removal.action.as_deref(), Some("app.toggle_sidebar"));
    assert_eq!(removal.keys, ["cmd+/"]);
    assert_eq!(removal.mode, None);
    assert_eq!(change.layer.bindings[0].keys, ["control+b"]);
}

#[test]
fn replacing_and_resetting_a_saved_mode_binding_preserves_other_layers() {
    let engine = engine();
    let old = rows(&engine, &layer()).into_iter().find(|row| row.action == "client.mode.enter").unwrap();
    assert!(propose(&engine, layer(), &old, Edit::Save, "ctrl+b>e", "{}").is_err());
    assert!(propose(&engine, layer(), &old, Edit::Save, "unknown/left", r#"{"name":"resize"}"#).is_err());
    assert!(propose(&engine, layer(), &old, Edit::Save, "ctrl+b>e", r#"{"name":"unknown"}"#).is_err());
    let saved = propose(&engine, layer(), &old, Edit::Save, "ctrl+b>e", r#"{"name":"resize"}"#).unwrap().layer;
    let old = rows(&engine, &saved).into_iter().find(|row| row.action == old.action).unwrap();
    let changed = propose(&engine, saved, &old, Edit::Save, "resize/ctrl+b>r", r#"{"name":"resize","once":true}"#).unwrap().layer;
    assert_eq!(changed.bindings.len(), 1);
    assert!(changed.removals.is_empty());
    assert_eq!(changed.bindings[0].mode.as_deref(), Some("resize"));
    assert_eq!(changed.bindings[0].keys, ["ctrl+b", "r"]);
    assert_eq!(changed.bindings[0].args, Some(json!({"name":"resize", "once":true})));
    let reset = propose(&engine, changed, &old, Edit::Reset, "", "").unwrap().layer;
    assert!(reset.bindings.is_empty());
    assert!(reset.removals.is_empty());
}

#[test]
fn an_unreadable_or_externally_changed_shortcut_file_stays_on_disk() {
    let dir = crate::test_dir::new("rex-shortcuts-");
    let opened = overrides::load(dir.path()).unwrap();
    let file = dir.path().join("shortcuts.json");
    for bytes in [
        b"broken".as_slice(),
        br#"{"version":2,"layer":{"name":"olo-user"}}"#,
        br#"{"version":1,"layer":{"name":"olo-user","bindings":[{"keys":["ctrl+j"],"action":"test","later":true}]}}"#,
        br#"{"version":1,"layer":{"name":"olo-user","bindings":[{"keys":["ctrl+not-a-key"],"action":"test"}]}}"#,
    ] {
        std::fs::write(&file, bytes).unwrap();
        assert!(overrides::load(dir.path()).is_err());
        assert!(overrides::save(dir.path(), &opened, layer()).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }
}

#[test]
fn an_inherited_alias_can_be_restored_after_reload() {
    let dir = crate::test_dir::new("rex-shortcut-alias-");
    let engine = engine();
    let old = rows(&engine, &layer()).into_iter().find(|r| r.action == "app.toggle_sidebar").unwrap();
    let opened = overrides::load(dir.path()).unwrap();
    let removed = propose(&engine, opened.layer.clone(), &old, Edit::Remove, "", "").unwrap().layer;
    overrides::save(dir.path(), &opened, removed).unwrap();
    let layer = overrides::load(dir.path()).unwrap().layer;
    let next = KeymapEngine::default();
    let restore = rows(&next, &layer).into_iter().find(|r| r.action == old.action).unwrap();
    assert!(restore.sequence.is_empty());
    let restored = propose(&next, layer, &restore, Edit::Reset, "", "").unwrap().layer;
    assert!(restored.removals.is_empty());
}

#[test]
fn direct_forward_shortcuts_are_editable_but_scoped_block_bindings_are_read_only() {
    let direct = KeymapBinding { keys: vec!["ctrl+g".into()], action: "client.key.forward".into(), ..Default::default() };
    let scoped = KeymapBinding { keys: vec!["ctrl+d".into()], block_type: Some("com.superlogical.fs".into()), ..direct.clone() };
    let engine = KeymapEngine::new(&[direct, scoped], &[], &[]);
    let rows = rows(&engine, &layer());
    let row = |keys: &str| rows.iter().find(|r| r.sequence == keys).unwrap();
    assert!(propose(&engine, layer(), row("ctrl+g"), Edit::Remove, "", "").is_ok());
    assert!(propose(&engine, layer(), row("ctrl+d"), Edit::Remove, "", "").is_err());
    assert_eq!(argument_hint(&engine, "client.tab.goto"), "JSON with index");
    assert_eq!(argument_hint(&engine, "window.select_1"), "No arguments");
}

#[test]
fn an_existing_layer_name_never_displaces_the_imported_bindings() {
    let base = [layer(), KeymapLayer { name: "olo-user-2".into(), ..Default::default() }];
    let mut stored = overrides::Stored::default();
    stored.layer = layer();
    stored.layer.bindings.push(KeymapBinding { action: "session.new".into(), keys: vec!["ctrl+g".into()], ..Default::default() });
    let merged = overrides::merge("local", &base, Some(&stored));
    assert_eq!(merged.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["olo-user", "olo-user-2", "olo-user-3"]);
    assert_eq!(merged[2].bindings[0].keys, ["ctrl+g"]);
    assert_eq!(stored.layer.name, "olo-user");
}

#[test]
fn only_the_local_keymap_receives_editor_arguments() {
    let inherited = KeymapBinding { action: "window.new".into(), keys: vec!["ctrl+b".into(), "t".into()], ..Default::default() };
    let base = [KeymapLayer { name: "Custom".into(), bindings: vec![inherited], ..Default::default() }];
    let mut stored = overrides::Stored::default();
    stored.layer = layer();
    stored.layer.bindings.push(KeymapBinding { action: "client.theme.import".into(), keys: vec!["ctrl+t".into()], args: Some(json!({"path":"/desktop/fixture/theme"})), ..Default::default() });
    let local = overrides::merge("local", &base, Some(&stored));
    assert_eq!(local[1].bindings[0].args, stored.layer.bindings[0].args);
    for host in ["work", "localhost", "local:other", ""] {
        let layers = overrides::merge(host, &base, Some(&stored));
        assert_eq!(serde_json::to_value(&layers).unwrap(), serde_json::to_value(&base).unwrap());
        let request = olo_rex_client::ControlClient::keymap_request(&[], &[], &layers).unwrap();
        assert!(!request.to_string().contains("/desktop/"));
        assert_eq!(request["overrides"][0]["bindings"][0]["action"], "window.new");
    }
}

#[test]
fn refreshing_rows_tracks_the_command_and_never_selects_its_replacement() {
    let mut rows = rows(&engine(), &layer());
    let old = rows[0].clone();
    rows.reverse();
    let all = (0..rows.len()).collect::<Vec<_>>();
    assert_eq!(selection(&rows, &all, Some(&old)), Some(rows.len() - 1));
    rows.pop();
    assert_eq!(selection(&rows, &all[..rows.len()], Some(&old)), None);
}

#[test]
fn normalized_server_shortcuts_still_match_the_original_local_row() {
    let mut changed = layer();
    changed.bindings.push(KeymapBinding { keys: vec!["Win+F".into(), "CTRL+K".into()], action: "pane.zoom".into(), ..Default::default() });
    let wire = KeymapBinding { keys: vec!["cmd+f".into(), "ctrl+k".into()], action: "pane.zoom".into(), source: Some(changed.name.clone()), ..Default::default() };
    let engine = KeymapEngine::new(&[wire], &[], &[]);
    let choices: Vec<_> = rows(&engine, &changed).into_iter().filter(|r| r.action == "pane.zoom").collect();
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].sequence, "cmd+f>ctrl+k");
    let removed = propose(&engine, changed, &choices[0], Edit::Remove, "", "").unwrap().layer;
    assert!(removed.bindings.is_empty());
    assert!(removed.removals.is_empty());
}

fn browser() -> CommandBrowser {
    CommandBrowser {
        categories: [("Shortcuts", "bound"), ("My changes", "custom"), ("Scripts", "server"), ("Navigation", "Session|client.sidebar.toggle"), ("All Commands", "all")]
            .into_iter()
            .map(|(name, scope)| (name.into(), scope.into()))
            .collect(),
        tools: [("Save", "save"), ("Reload", "reload"), ("Play", "run")].into_iter().map(|(name, action)| (name.into(), action.into())).collect(),
        ..Default::default()
    }
    .clean()
}

#[test]
fn otalk_sections_filter_the_effective_bindings_without_creating_actions() {
    let engine = engine();
    let mut layer = layer();
    layer.removals.push(KeymapRemoval { action: Some("client.mode.enter".into()), keys: vec!["ctrl+j".into()], mode: None });
    let rows = rows(&engine, &layer);
    let browser = browser();
    let visible = |category, query: &str| browser.visible(category, &rows, &layer, query).into_iter().map(|i| rows[i].action.as_str()).collect::<Vec<_>>();
    assert_eq!(visible(0, "cmd+/"), ["app.toggle_sidebar"]);
    assert_eq!(visible(1, ""), ["client.mode.enter"]);
    assert_eq!(visible(2, "init.lua"), ["layout"]);
    assert!(visible(3, "").contains(&"app.toggle_sidebar"));
    assert!(visible(3, "").contains(&"session.undo_close"));
    assert_eq!(visible(4, "").len(), rows.len());
    assert!(!visible(4, "").contains(&"internal"));
    assert!(visible(99, "").is_empty());
}

#[test]
fn otalk_tool_order_is_explicit_and_a_label_cannot_change_an_operation() {
    let mut browser = browser();
    browser.tools.extend([("Save".into(), "run".into()), ("Run".into(), "client.sidebar.toggle".into()), ("Delete".into(), "remove-all".into())]);
    let browser = browser.clean();
    let controls = browser.buttons().collect::<Vec<_>>();
    assert_eq!(controls, [(Tool::Save, "Save"), (Tool::Reload, "Reload"), (Tool::Run, "Play")]);
    assert!(!browser.offers(Tool::Remove));
    assert_eq!(Tool::Run.caption("Selected"), format!("{} · Selected", olo_kit::words::tr("Run")));
    assert!(!CommandBrowser::default().offers(Tool::Run));
}

#[test]
fn reordering_otalk_categories_follows_the_filter_not_the_old_row_number() {
    let before = browser();
    let mut after = before.clone();
    after.categories.reverse();
    after.categories[4].0 = "Assigned keys".into();
    assert_eq!(after.follow(&before, 0), 4);
    after.categories.pop();
    assert_eq!(after.follow(&before, 0), 0);
    assert_eq!(after.follow(&before, 17), 0);
}

#[test]
fn the_palette_only_runs_visible_commands_and_cannot_write_shortcuts() {
    let mut config = browser();
    config.palette = "Studio".into();
    let palette = Browser::Palette(ui::WinId(3));
    assert_eq!(palette.title(&config), "Studio");
    assert_eq!(palette.tools(&config).collect::<Vec<_>>(), [(Tool::Run, "Play")]);
    let mut layer = layer();
    layer.bindings.push(KeymapBinding { keys: vec!["ctrl+s".into()], action: "internal".into(), ..Default::default() });
    let rows = rows(&engine(), &layer);
    let row = |id: &str| rows.iter().find(|r| r.action == id).unwrap();
    for id in ["layout", "app.toggle_sidebar", "client.shortcuts.edit"] {
        assert!(palette.runnable(row(id)), "{id}");
    }
    for id in ["internal", "client.palette.toggle", "client.key.forward", "pane.send_key"] {
        assert!(!palette.runnable(row(id)), "{id}");
    }
    let mut reserved = row("layout").clone();
    reserved.forwarded = true;
    assert!(!palette.runnable(&reserved));
    config.tools.retain(|(_, id)| id != "run");
    assert_eq!(palette.tools(&config).count(), 0);
}

#[test]
fn a_pending_click_expires_even_if_a_removed_tool_returns() {
    let rendered = Arc::new(browser());
    let mut views = Editors { current: Some(rendered.clone()), windows: Vec::new() };
    assert!(views.accepts(&rendered));
    views.current = Some(Arc::new(CommandBrowser::default()));
    assert!(!views.accepts(&rendered));
    views.current = Some(Arc::new(browser()));
    assert!(!views.accepts(&rendered));
}
